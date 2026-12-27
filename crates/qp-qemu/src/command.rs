//! QEMU 11.1.4 command-line builder encoding the verified low-latency Android gaming stack.

use std::path::PathBuf;

use qp_core::config::{
    DeviceProfileCatalog, DeviceProfileMode, InstanceSettings, MAX_HIGH_FPS, MAX_STANDARD_FPS,
    MAX_ULTRA_HIGH_FPS,
};
use qp_core::models::{GpuInfo, NativeBridgeMode, RendererMode};
use qp_core::paths::AppPaths;

use crate::gpu::vendor_env_vars_for_mode;
use crate::provision::{
    resolve_custom_qemu_lib_dir, resolve_qemu_binary, resolve_qemu_firmware_dir,
};
use crate::{QemuError, QemuResult};

const DEFAULT_SMBIOS_MANUFACTURER: &str = "Google";
const DEFAULT_SMBIOS_PRODUCT: &str = "Pixel Tablet";
const DEFAULT_SMBIOS_BOARD: &str = "tangorpro";

fn sanitize_smbios_value(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| *ch != ',' && !ch.is_control())
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_smbios_identity(
    settings: &InstanceSettings,
) -> (String, String, String, String, String, String, u32) {
    let dp = &settings.device_profile;
    let preset = settings.resolved_preset();
    match dp.mode {
        DeviceProfileMode::Preset => (
            sanitize_smbios_value(preset.manufacturer, DEFAULT_SMBIOS_MANUFACTURER),
            sanitize_smbios_value(preset.model, DEFAULT_SMBIOS_PRODUCT),
            sanitize_smbios_value(preset.board, DEFAULT_SMBIOS_BOARD),
            sanitize_smbios_value(preset.incremental, "1.0"),
            sanitize_smbios_value(preset.bios_date, "05/05/2023"),
            sanitize_smbios_value(preset.soc_manufacturer, "Qualcomm"),
            preset.cpu_max_mhz,
        ),
        DeviceProfileMode::Custom => (
            sanitize_smbios_value(&dp.manufacturer, DEFAULT_SMBIOS_MANUFACTURER),
            sanitize_smbios_value(&dp.model, DEFAULT_SMBIOS_PRODUCT),
            sanitize_smbios_value(&dp.brand, DEFAULT_SMBIOS_BOARD),
            sanitize_smbios_value(preset.incremental, "1.0"),
            sanitize_smbios_value(preset.bios_date, "05/05/2023"),
            sanitize_smbios_value(preset.soc_manufacturer, "Qualcomm"),
            preset.cpu_max_mhz,
        ),
    }
}

fn sanitize_cmdline_token(raw: &str) -> String {
    raw.trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect()
}

/// Guest audio device attached to PipeWire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AudioDeviceKind {
    /// Paravirtual VirtIO sound device (required for clean AOSP GKI kernels).
    #[default]
    VirtioSound,
    /// Legacy Intel HDA fallback for distro kernels that omit `virtio_snd`.
    IntelHda,
}

fn sanitize_acpi_oem(raw: &str, max_len: usize, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(max_len)
        .collect::<String>()
        .to_ascii_uppercase();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Returns `true` only when `O_DIRECT` is safe and supported on `path`.
/// On Btrfs, CoW files can fall back to buffered I/O or trigger extra overhead under `O_DIRECT`,
/// so we require `FS_NOCOW_FL` (`chattr +C`) to be set on the file.
pub(crate) fn supports_direct_io_safely(path: &std::path::Path) -> bool {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::OpenOptionsExt;

    const BTRFS_SUPER_MAGIC: u64 = 0x9123_683e;
    const FS_IOC_GETFLAGS: nix::libc::Ioctl = 0x8008_6601u32 as nix::libc::Ioctl;
    const FS_NOCOW_FL: nix::libc::c_long = 0x0080_0000;

    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    let mut stat: nix::libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c_path` is NUL-terminated and `stat` is valid writable memory.
    let rc = unsafe { nix::libc::statfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return false;
    }
    let is_btrfs = (stat.f_type as u64) == BTRFS_SUPER_MAGIC;
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECT)
        .open(path)
    else {
        return false;
    };
    if is_btrfs {
        let mut flags: nix::libc::c_long = 0;
        // SAFETY: FS_IOC_GETFLAGS operates on a valid open regular file fd and a c_long.
        if unsafe { nix::libc::ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) } != 0 {
            return false;
        }
        if (flags & FS_NOCOW_FL) == 0 {
            return false;
        }
    }
    true
}

/// Complete launch parameters needed to build a `qemu-system-x86_64` invocation.
#[derive(Debug, Clone)]
pub struct VmLaunchSpec {
    pub settings: InstanceSettings,
    pub paths: AppPaths,
    pub gpu: Option<GpuInfo>,
    pub userdata_path: PathBuf,
    pub system_efs: Option<PathBuf>,
    pub iso_fallback: Option<PathBuf>,
    pub kernel_path: Option<PathBuf>,
    pub initrd_path: Option<PathBuf>,
    pub teto_overlay: Option<PathBuf>,
    pub gapps_image: Option<PathBuf>,
    pub audio_device: AudioDeviceKind,
    pub adb_enabled: bool,
    pub adb_port: u16,
    /// Host monitor refresh rate (Hz) used to avoid generating frames above compositor scanout.
    pub host_refresh_hz: Option<u32>,
    /// Enables `-overcommit cpu-pm=on` when vCPUs leave >= 2 spare physical cores and Eco Mode is off.
    pub enable_cpu_pm: bool,
    pub extra_cmdline: Vec<String>,
}

fn escape_qemu_opt_value(raw: &str) -> String {
    raw.replace(',', ",,")
}

fn has_enough_2m_hugepages(ram_mb: u32) -> bool {
    let needed = (ram_mb as u64).div_ceil(2);
    std::fs::read_to_string("/sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .is_some_and(|free| free >= needed)
}

fn can_memlock_ram(ram_mb: u32) -> bool {
    let mut rl = nix::libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit fills a valid stack rlimit struct.
    if unsafe { nix::libc::getrlimit(nix::libc::RLIMIT_MEMLOCK, &mut rl) } != 0 {
        return false;
    }
    if rl.rlim_cur == nix::libc::RLIM_INFINITY {
        return true;
    }
    let need_bytes = (ram_mb as u64).saturating_add(256).saturating_mul(1024 * 1024);
    rl.rlim_cur >= need_bytes
}

fn host_is_amd_cpu() -> bool {
    std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .is_some_and(|txt| txt.contains("AuthenticAMD"))
}

fn has_passt_binary() -> bool {
    which::which("passt").is_ok()
}

/// Resolves the guest display refresh target according to the selected FPS tier.
/// Standard mode caps at 60 Hz, High FPS caps at 240 Hz (clamped to host refresh only with VSync),
/// and Ultra-High FPS allows up to 1000 Hz without clamping to 240 Hz or host refresh rate.
pub fn resolve_display_target_fps(
    fps_cap: u32,
    high_fps_enabled: bool,
    ultra_high_fps_enabled: bool,
    vsync_enabled: bool,
    host_refresh_hz: Option<u32>,
) -> u32 {
    if !high_fps_enabled {
        return fps_cap.clamp(1, MAX_STANDARD_FPS);
    }
    if ultra_high_fps_enabled {
        return fps_cap.clamp(1, MAX_ULTRA_HIGH_FPS);
    }
    let capped = fps_cap.clamp(1, MAX_HIGH_FPS);
    if vsync_enabled {
        if let Some(hz) = host_refresh_hz {
            if hz >= 60 {
                return capped.min(hz);
            }
        }
    }
    capped
}

/// Fully constructed QEMU executable, arguments, and vendor-matched environment variables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuCommandSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Builds the exact QEMU 11.1.4 command line and environment for `spec`.
///
/// Enforces key correctness invariants:
/// - `vmport=off` on `-machine q35`
/// - `max_hostmem=<N>G` alongside `hostmem=<N>G` (default `2G`)
/// - `virtio-multitouch-pci` without `virtio-tablet-pci` (avoids `BTN_TOUCH` capture conflict)
/// - `GRALLOC=minigbm_gbm_mesa`, `GRALLOC4_MINIGBM=1`, and `8250.nr_uarts=1` on kernel cmdline
/// - `QP_DISABLE_ADB=1` with no `hostfwd` / `androidboot.adb.tcp.port` when `adb_enabled` is false;
///   `QP_DEV_ADB=1`, `androidboot.adb.tcp.port=5555`, and `hostfwd` when `adb_enabled` is true
pub fn build_qemu_command(spec: &VmLaunchSpec) -> QemuResult<QemuCommandSpec> {
    if spec.system_efs.is_none() && spec.iso_fallback.is_none() {
        return Err(QemuError::InvalidConfig(
            "either system.efs or an ISO fallback image must be specified".to_string(),
        ));
    }
    if spec.adb_enabled && spec.adb_port < 1024 {
        return Err(QemuError::InvalidConfig(format!(
            "ADB host port {} must be >= 1024",
            spec.adb_port
        )));
    }
    if spec.settings.graphics.renderer_api.is_hardware() && spec.gpu.is_none() {
        return Err(QemuError::NoGpuAvailable);
    }

    let id = &spec.settings.instance_id;
    let ram_mb = spec.settings.ram_mb.max(600);
    let vcpus = spec.settings.vcpu_count.max(1);
    let width = spec.settings.display.width.max(320);
    let height = spec.settings.display.height.max(240);
    let dpi = spec.settings.display.dpi;
    let fps = resolve_display_target_fps(
        spec.settings.fps_cap,
        spec.settings.high_fps_enabled,
        spec.settings.ultra_high_fps_enabled,
        spec.settings.vsync_enabled,
        spec.host_refresh_hz,
    );
    let hostmem_gb = spec.settings.graphics.max_hostmem_gb.max(1);

    let (smbios_mfr, smbios_product, smbios_board, bios_ver, bios_date, soc_mfr, cpu_max_mhz) =
        resolve_smbios_identity(&spec.settings);
    let preset = spec.settings.resolved_preset();
    let serial = spec.settings.effective_serial();
    let mac = spec.settings.effective_mac();
    let disk_tag: String = id
        .as_str()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(6)
        .collect::<String>()
        .to_ascii_uppercase();

    let (program, is_custom_qemu) = resolve_qemu_binary(&spec.paths);
    let custom_lib_dir = resolve_custom_qemu_lib_dir(&spec.paths);

    let oem_id = sanitize_acpi_oem(&smbios_mfr, 6, "GOOGLE");
    let oem_table_id = sanitize_acpi_oem(&smbios_board, 8, "ANDROID");
    let mut machine_arg =
        "q35,accel=kvm,kernel-irqchip=on,vmport=off,hpet=off,i8042=off,smm=off,mem-merge=off,dump-guest-core=off,smbus=off"
            .to_string();
    if spec.system_efs.is_some() {
        machine_arg.push_str(",sata=off");
    }
    machine_arg.push_str(&format!(
        ",x-oem-id={oem_id},x-oem-table-id={oem_table_id},memory-backend=qp_ram"
    ));
    let prealloc_threads = vcpus.clamp(1, 8);
    // Keep reserved huge pages and A17 on their existing allocation policy.
    let hugepages = has_enough_2m_hugepages(ram_mb);
    let lazy_ram = spec.settings.android_api_level == 33 && !hugepages;
    let allocation = if lazy_ram {
        "prealloc=off".to_string()
    } else {
        format!("prealloc=on,prealloc-threads={prealloc_threads}")
    };
    let mem_backend_arg = if hugepages {
        format!(
            "memory-backend-memfd,id=qp_ram,size={ram_mb}M,share=on,hugetlb=on,hugetlbsize=2M,dump=off,{allocation}"
        )
    } else if is_custom_qemu
        || matches!(
            spec.settings.graphics.renderer_api,
            RendererMode::MesaVenus | RendererMode::RutabagaVulkan
        )
    {
        // Custom QEMU applies QEMU_MADV_HUGEPAGE to memfd so 2 MiB ShmemHugePages work with
        // shmem_enabled=advise alongside zero-copy udmabuf/Venus/Rutabaga mappings.
        format!(
            "memory-backend-memfd,id=qp_ram,size={ram_mb}M,share=on,dump=off,{allocation}"
        )
    } else {
        format!(
            "memory-backend-ram,id=qp_ram,size={ram_mb}M,merge=off,dump=off,{allocation}"
        )
    };

    let cpu_arg = {
        let mut flags = String::from(
            "host,+invtsc,+kvmclock,+kvm-steal-time,+kvm-pv-eoi,+kvm-pv-unhalt,+kvm-pv-tlb-flush,+kvm-pv-ipi,+kvm-poll-control,+kvm-pv-sched-yield",
        );
        if spec.settings.hide_hypervisor {
            // Clear CPUID leaf 1 ECX bit 31 (hides `/proc/cpuinfo` `hypervisor` flag for
            // Promon SHIELD / anti-cheats on Android 13 & 17) while keeping KVM paravirt
            // accelerations (pv-tlb-flush, pv-ipi, pv-unhalt, steal-time, kvmclock) active.
            flags.push_str(",-hypervisor");
        }
        if spec.enable_cpu_pm {
            flags.push_str(",+kvm-hint-dedicated");
        }
        if host_is_amd_cpu() {
            flags.push_str(",+topoext");
        }
        flags.push_str(",migratable=no,host-cache-info=on,l3-cache=on,host-phys-bits=on,pmu=off");
        flags
    };

    let mut args = vec![
        "-name".to_string(),
        format!("QemuPlay-{id}"),
        "-nodefaults".to_string(),
        "-no-user-config".to_string(),
        "-rtc".to_string(),
        "base=utc,clock=host".to_string(),
        "-machine".to_string(),
        machine_arg,
        "-global".to_string(),
        "kvm-pit.lost_tick_policy=discard".to_string(),
        "-smbios".to_string(),
        format!("type=0,vendor={smbios_mfr},version={bios_ver},date={bios_date}"),
        "-smbios".to_string(),
        format!(
            "type=1,manufacturer={smbios_mfr},product={smbios_product},version=1.0,serial={serial},family={}",
            preset.smbios_family
        ),
        "-smbios".to_string(),
        format!("type=2,manufacturer={smbios_mfr},product={smbios_board},version=1.0,serial=MB{serial}"),
        "-smbios".to_string(),
        format!("type=3,manufacturer={smbios_mfr},version=1.0,serial=CH{serial}"),
        "-smbios".to_string(),
        format!(
            "type=4,sock_pfx=CPU,manufacturer={soc_mfr},version={},max-speed={cpu_max_mhz},current-speed={cpu_max_mhz}",
            preset.soc_model
        ),
        "-smbios".to_string(),
        format!("type=17,loc_pfx=DIMM,bank=BANK0,manufacturer=Samsung,serial=DM{serial},speed=4266"),
        "-object".to_string(),
        mem_backend_arg,
        "-cpu".to_string(),
        cpu_arg,
        "-smp".to_string(),
        format!("{vcpus},sockets=1,cores={vcpus},threads=1"),
        "-m".to_string(),
        format!("{ram_mb}M"),
        "-vga".to_string(),
        "none".to_string(),
    ];
    if spec.enable_cpu_pm {
        args.extend(["-overcommit".to_string(), "cpu-pm=on".to_string()]);
    }
    if can_memlock_ram(ram_mb) {
        args.extend(["-overcommit".to_string(), "mem-lock=on".to_string()]);
    }

    let vsync_enabled = spec.settings.vsync_enabled;
    let (gpu_device, display_arg, mut env) = match spec.settings.graphics.renderer_api {
        RendererMode::VirGl => {
            let gpu = spec.gpu.as_ref().ok_or(QemuError::NoGpuAvailable)?;
            (
                format!(
                    "virtio-gpu-gl-pci,packed=on,disable-legacy=on,edid=off,xres={width},yres={height},blob=on,ioeventfd=on,hostmem={hostmem_gb}G,max_hostmem={hostmem_gb}G"
                ),
                format!(
                    "dbus,p2p=yes,gl=on,rendernode={}",
                    escape_qemu_opt_value(&gpu.render_node.display().to_string())
                ),
                vendor_env_vars_for_mode(gpu, vsync_enabled)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        }
        RendererMode::MesaVenus => {
            let gpu = spec.gpu.as_ref().ok_or(QemuError::NoGpuAvailable)?;
            (
                format!(
                    "virtio-gpu-gl-pci,packed=on,disable-legacy=on,edid=off,xres={width},yres={height},blob=on,ioeventfd=on,venus=on,hostmem={hostmem_gb}G,max_hostmem={hostmem_gb}G"
                ),
                format!(
                    "dbus,p2p=yes,gl=on,rendernode={}",
                    escape_qemu_opt_value(&gpu.render_node.display().to_string())
                ),
                vendor_env_vars_for_mode(gpu, vsync_enabled)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        }
        RendererMode::RutabagaVulkan => {
            let gpu = spec.gpu.as_ref().ok_or(QemuError::NoGpuAvailable)?;
            (
                format!(
                    "virtio-gpu-rutabaga-pci,packed=on,disable-legacy=on,edid=off,xres={width},yres={height},blob=on,ioeventfd=on,gfxstream-vulkan=on,hostmem={hostmem_gb}G,max_hostmem={hostmem_gb}G,wsi=surfaceless"
                ),
                format!(
                    "dbus,p2p=yes,gl=on,rendernode={}",
                    escape_qemu_opt_value(&gpu.render_node.display().to_string())
                ),
                vendor_env_vars_for_mode(gpu, vsync_enabled)
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            )
        }
        RendererMode::Software => (
            format!("virtio-gpu-pci,edid=off,xres={width},yres={height}"),
            "dbus,p2p=yes,gl=off".to_string(),
            vec![
                (
                    "__GL_SYNC_TO_VBLANK".to_string(),
                    if vsync_enabled { "1" } else { "0" }.to_string(),
                ),
                (
                    "vblank_mode".to_string(),
                    if vsync_enabled { "3" } else { "0" }.to_string(),
                ),
            ],
        ),
    };
    if is_custom_qemu {
        if let Some(fw_dir) = resolve_qemu_firmware_dir() {
            args.extend(["-L".to_string(), fw_dir.display().to_string()]);
        }
    }
    if let Some(ref lib_dir) = custom_lib_dir {
        let prefix = lib_dir.display().to_string();
        if let Some((_, val)) = env.iter_mut().find(|(k, _)| k == "LD_LIBRARY_PATH") {
            if val.is_empty() {
                *val = prefix;
            } else {
                *val = format!("{prefix}:{val}");
            }
        } else {
            let inherited = std::env::var("LD_LIBRARY_PATH").unwrap_or_default();
            let combined = if inherited.is_empty() {
                prefix
            } else {
                format!("{prefix}:{inherited}")
            };
            env.push(("LD_LIBRARY_PATH".to_string(), combined));
        }
    }

    if let Some(gpu) = spec.gpu.as_ref() {
        let shader_dir = spec.paths.cache_dir.join("shaders");
        if gpu.vendor == qp_core::models::GpuVendor::Nvidia {
            env.push((
                "__GL_SHADER_DISK_CACHE_PATH".to_string(),
                shader_dir.display().to_string(),
            ));
        } else if matches!(
            gpu.vendor,
            qp_core::models::GpuVendor::Amd | qp_core::models::GpuVendor::Intel
        ) {
            env.push((
                "MESA_SHADER_CACHE_DIR".to_string(),
                shader_dir.display().to_string(),
            ));
            if spec.settings.graphics.renderer_api.is_hardware()
                && crate::gpu::needs_amd_cross_gpu_linear_dmabuf(gpu)
            {
                env.push((
                    "AMD_DEBUG".to_string(),
                    "notiling,nodcc,export_modifier".to_string(),
                ));
            }
        }
    }

    env.push((
        "QP_AUDIO_PROFILE".to_string(),
        spec.settings.audio.profile.as_str().to_string(),
    ));
    env.push((
        "QP_AUDIO_PROFILE_FILE".to_string(),
        spec.paths.audio_profile_file(id).display().to_string(),
    ));

    args.extend([
        "-device".to_string(),
        gpu_device,
        "-display".to_string(),
        display_arg,
        // Intentionally omit virtio-tablet-pci so BTN_TOUCH routes exclusively to virtio-multitouch-pci.
        "-device".to_string(),
        "virtio-multitouch-pci,packed=on,disable-legacy=on,serial=FTS3528A01".to_string(),
        "-device".to_string(),
        "virtio-keyboard-pci,packed=on,disable-legacy=on,serial=GPIOKEYS01".to_string(),
        "-device".to_string(),
        "virtio-rng-pci".to_string(),
        "-audiodev".to_string(),
        resolve_audiodev_arg(),
    ]);

    if lazy_ram {
        // Report free guest pages without changing the configured balloon target.
        args.extend([
            "-device".to_string(),
            "virtio-balloon-pci,free-page-reporting=on".to_string(),
        ]);
    }

    match spec.audio_device {
        AudioDeviceKind::VirtioSound => {
            let sound_dev = if spec.settings.audio.input_device == "disabled" {
                "virtio-sound-pci,packed=on,disable-legacy=on,audiodev=qp_audio,streams=1"
            } else {
                "virtio-sound-pci,packed=on,disable-legacy=on,audiodev=qp_audio"
            };
            args.extend(["-device".to_string(), sound_dev.to_string()]);
        }
        AudioDeviceKind::IntelHda => {
            args.extend([
                "-device".to_string(),
                "intel-hda".to_string(),
                "-device".to_string(),
                "hda-duplex,audiodev=qp_audio".to_string(),
            ]);
        }
    }

    // With GKI 6.12, bulk adb pulls over passt forwarding can stall eth0
    // (NETDEV WATCHDOG). Use slirp for that developer configuration only.
    let use_passt = is_custom_qemu
        && has_passt_binary()
        && !(spec.settings.android_api_level == 37 && spec.adb_enabled);
    let mut netdev = if use_passt {
        if spec.adb_enabled {
            format!(
                "passt,id=qp_net,tcp-ports=127.0.0.1/{}:5555,udp-ports=none",
                spec.adb_port
            )
        } else {
            "passt,id=qp_net,tcp-ports=none,udp-ports=none".to_string()
        }
    } else if spec.adb_enabled {
        format!(
            "user,id=qp_net,hostfwd=tcp:127.0.0.1:{}-:5555",
            spec.adb_port
        )
    } else {
        "user,id=qp_net".to_string()
    };
    let data_cache = if supports_direct_io_safely(&spec.userdata_path) {
        "none"
    } else {
        "writeback"
    };
    if !use_passt || spec.settings.android_api_level == 37 {
        netdev.push_str(",ipv6=off");
    }
    let data_queues = vcpus.clamp(2, 4);
    let need_ro_iothread =
        spec.system_efs.is_some() || spec.teto_overlay.is_some() || spec.gapps_image.is_some();
    args.extend([
        "-netdev".to_string(),
        netdev,
        "-device".to_string(),
        format!("virtio-net-pci,packed=on,disable-legacy=on,netdev=qp_net,mac={mac}"),
        "-object".to_string(),
        "iothread,id=io_data,aio-max-batch=128".to_string(),
    ]);
    if need_ro_iothread {
        args.extend([
            "-object".to_string(),
            "iothread,id=io_ro,poll-max-ns=0".to_string(),
        ]);
    }
    args.extend([
        "-drive".to_string(),
        format!(
            "id=qp_data,if=none,file={},format=raw,cache={data_cache},aio=io_uring,discard=unmap,detect-zeroes=unmap",
            escape_qemu_opt_value(&spec.userdata_path.display().to_string())
        ),
        "-device".to_string(),
        format!(
            "virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_data,iothread=io_data,num-queues={data_queues},logical_block_size=4096,physical_block_size=4096,discard_granularity=4096,serial=UFS001{disk_tag}"
        ),
    ]);

    if let Some(ref system_efs) = spec.system_efs {
        args.extend([
            "-drive".to_string(),
            format!(
                "id=qp_sys,if=none,readonly=on,file={},format=raw,cache=writeback,aio=io_uring",
                escape_qemu_opt_value(&system_efs.display().to_string())
            ),
            "-device".to_string(),
            format!(
                "virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_sys,iothread=io_ro,num-queues=2,serial=UFS002{disk_tag}"
            ),
        ]);
    } else if let Some(ref iso) = spec.iso_fallback {
        args.extend([
            "-drive".to_string(),
            format!(
                "id=qp_cd,if=none,readonly=on,file={},media=cdrom",
                escape_qemu_opt_value(&iso.display().to_string())
            ),
            "-device".to_string(),
            "ide-cd,drive=qp_cd".to_string(),
        ]);
    }

    let use_teto = spec.teto_overlay.is_some();
    if spec.gapps_image.is_some() && (!use_teto || spec.system_efs.is_none()) {
        return Err(QemuError::InvalidConfig(
            "GApps requires system and bridge disks before vdd".into(),
        ));
    }
    for (image, name, index) in [
        (&spec.teto_overlay, "qp_ov", 3),
        (&spec.gapps_image, "qp_gapps", 4),
    ] {
        if let Some(image) = image {
            args.extend([
                "-drive".to_string(),
                format!(
                    "id={name},if=none,readonly=on,file={},format=raw,cache=writeback,aio=io_uring",
                    escape_qemu_opt_value(&image.display().to_string())
                ),
                "-device".to_string(),
                format!(
                    "virtio-blk-pci,packed=on,disable-legacy=on,drive={name},iothread=io_ro,num-queues=1,serial=UFS00{index}{disk_tag}"
                ),
            ]);
        }
    }

    if let Some(ref kernel) = spec.kernel_path {
        args.extend(["-kernel".to_string(), kernel.display().to_string()]);
        if let Some(ref initrd) = spec.initrd_path {
            args.extend(["-initrd".to_string(), initrd.display().to_string()]);
        }
        let bridge_flag = if use_teto { "teto" } else { "ndk" };
        let default_mode = match spec.settings.native_bridge {
            NativeBridgeMode::Teto => "teto",
            NativeBridgeMode::NdkTranslation => "ndk",
        };
        let mut rules = vec![format!("default64:{default_mode}")];
        for (pkg, mode) in &spec.settings.per_app_native_bridge {
            let clean_pkg: String = pkg
                .trim()
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
                .collect();
            if clean_pkg.is_empty() || clean_pkg == "default64" {
                continue;
            }
            let mode_str = match mode {
                NativeBridgeMode::Teto => "teto",
                NativeBridgeMode::NdkTranslation => "ndk",
            };
            rules.push(format!("{clean_pkg}:{mode_str}"));
        }
        let rules_arg = rules.join(",");
        let carrier = DeviceProfileCatalog::resolve_carrier(&spec.settings.device_profile.carrier_code);
        let audio_volume = spec.settings.audio.volume.min(100);
        let mut cmdline = format!(
            "root=/dev/ram0 8250.nr_uarts=1 console=ttyS0,115200n8 loglevel=3 mitigations=off audit=0 skew_tick=1 \
nowatchdog nmi_watchdog=0 kfence.sample_interval=0 transparent_hugepage=madvise tsc=reliable clocksource=tsc SRC= DATA=vda \
HWC=drm_minigbm GRALLOC=minigbm_gbm_mesa GRALLOC4_MINIGBM=1 FFMPEG_HWACCEL_DISABLE=1 SETUPWIZARD=0 \
DPI={dpi} video=Virtual-1:{width}x{height}MR@{fps} QP_TARGET_FPS={fps} QP_AUDIO_VOLUME={audio_volume} QP_BRIDGE={bridge_flag} \
QP_BRIDGE_RULES={rules_arg} QP_PROFILE={} QP_CARRIER={} QP_SERIAL={serial}",
            preset.id, carrier.code
        );
        if spec.settings.android_api_level == 37 {
            cmdline.push_str(&format!(
                " QP_RAW_SYSTEM=1 QP_VK=virtio androidboot.hardware=bliss_x86_64_tablet \
androidboot.verifiedbootstate=green androidboot.flash.locked=1 androidboot.vbmeta.device_state=locked androidboot.serialno={serial}"
            ));
            if spec.gapps_image.is_some() {
                cmdline.push_str(" QP_GAPPS=1");
            }
        }
        if custom_lib_dir.is_some() {
            cmdline.push_str(" QP_NATIVE_YUV=1");
        }
        if spec.settings.device_profile.mode == DeviceProfileMode::Custom {
            let cmfr = sanitize_cmdline_token(&spec.settings.device_profile.manufacturer);
            let cbrand = sanitize_cmdline_token(&spec.settings.device_profile.brand);
            let cmodel = sanitize_cmdline_token(&spec.settings.device_profile.model);
            if !cmfr.is_empty() {
                cmdline.push_str(&format!(" QP_CUSTOM_MFR={cmfr}"));
            }
            if !cbrand.is_empty() {
                cmdline.push_str(&format!(" QP_CUSTOM_BRAND={cbrand}"));
            }
            if !cmodel.is_empty() {
                cmdline.push_str(&format!(" QP_CUSTOM_MODEL={cmodel}"));
            }
        }
        if spec.adb_enabled {
            cmdline.push_str(" androidboot.adb.tcp.port=5555 QP_DEV_ADB=1");
        } else {
            cmdline.push_str(" QP_DISABLE_ADB=1");
        }
        for extra in &spec.extra_cmdline {
            let trimmed = extra.trim();
            if !trimmed.is_empty() {
                cmdline.push(' ');
                cmdline.push_str(trimmed);
            }
        }
        args.extend(["-append".to_string(), cmdline]);
    }

    args.extend([
        "-device".to_string(),
        "virtio-serial-pci,packed=on,disable-legacy=on,id=qp_vserial".to_string(),
        "-chardev".to_string(),
        format!(
            "socket,id=qp_ctrl,path={},server=on,wait=off",
            escape_qemu_opt_value(&spec.paths.ctrl_sock(id).display().to_string())
        ),
        "-device".to_string(),
        "virtserialport,bus=qp_vserial.0,chardev=qp_ctrl,name=qemuplay.ctrl".to_string(),
        "-chardev".to_string(),
        format!(
            "socket,id=qp_xfer,path={},server=on,wait=off",
            escape_qemu_opt_value(&spec.paths.xfer_sock(id).display().to_string())
        ),
        "-device".to_string(),
        "virtserialport,bus=qp_vserial.0,chardev=qp_xfer,name=qemuplay.xfer".to_string(),
        "-qmp".to_string(),
        format!(
            "unix:{},server=on,wait=off",
            escape_qemu_opt_value(&spec.paths.qmp_sock(id).display().to_string())
        ),
        "-chardev".to_string(),
        format!(
            "socket,id=qp_serial,path={},server=on,wait=off,logfile={},logappend=off",
            escape_qemu_opt_value(&spec.paths.serial_sock(id).display().to_string()),
            escape_qemu_opt_value(&spec.paths.serial_log(id).display().to_string())
        ),
        "-serial".to_string(),
        "chardev:qp_serial".to_string(),
        "-no-reboot".to_string(),
    ]);

    Ok(QemuCommandSpec {
        program,
        args,
        env,
    })
}

fn resolve_audiodev_arg_from_env(
    pw_runtime_dir: Option<&std::path::Path>,
    xdg_runtime_dir: Option<&std::path::Path>,
    pulse_server: Option<&str>,
) -> String {
    if pw_runtime_dir.is_some_and(|d| d.join("pipewire-0").exists())
        || xdg_runtime_dir.is_some_and(|d| d.join("pipewire-0").exists())
    {
        // Keep QEMU's mixeng enabled: with mixing-engine=off, pwaudio's highwater_mark caps
        // the PipeWire ring below graph quantum (e.g. 512 vs 1024 frames), so playback_on_process
        // repeatedly emits partial buffers followed by immediate silence (audible crackles).
        // 40 ms ring target + 5 ms refill timer leaves ample slack under CPU load.
        return "pipewire,id=qp_audio,timer-period=5000,out.mixing-engine=on,out.fixed-settings=on,out.frequency=48000,out.channels=2,out.latency=40000,out.buffer-length=40000".to_string();
    }
    if pulse_server.is_some_and(|s| !s.trim().is_empty())
        || xdg_runtime_dir.is_some_and(|d| d.join("pulse/native").exists())
    {
        return "pa,id=qp_audio".to_string();
    }
    "none,id=qp_audio".to_string()
}

fn resolve_audiodev_arg() -> String {
    let pw_dir = std::env::var_os("PIPEWIRE_RUNTIME_DIR").map(PathBuf::from);
    let xdg_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    let pulse_srv = std::env::var("PULSE_SERVER").ok();
    resolve_audiodev_arg_from_env(
        pw_dir.as_deref(),
        xdg_dir.as_deref(),
        pulse_srv.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use qp_core::models::{GpuVendor, InstanceId};

    fn sample_spec(renderer: RendererMode, adb_enabled: bool) -> VmLaunchSpec {
        let mut settings = InstanceSettings {
            instance_id: InstanceId::new("test1").expect("valid id"),
            vcpu_count: 6,
            ram_mb: 6144,
            fps_cap: 240,
            ..InstanceSettings::default()
        };
        settings.display.width = 1600;
        settings.display.height = 900;
        settings.display.dpi = 160;
        settings.graphics.renderer_api = renderer;
        settings.graphics.max_hostmem_gb = 2;

        let gpu = GpuInfo {
            vendor: GpuVendor::Nvidia,
            vendor_id: 0x10de,
            device_id: 0x2d05,
            name: "NVIDIA RTX".to_string(),
            render_node: PathBuf::from("/dev/dri/renderD129"),
            driver: "nvidia".to_string(),
            supports_vulkan: true,
            supports_astc_hw: false,
            is_discrete: true,
        };

        VmLaunchSpec {
            settings,
            paths: AppPaths::with_base("/tmp/cfg", "/tmp/data", "/tmp/cache", "/tmp/run"),
            gpu: Some(gpu),
            userdata_path: PathBuf::from("/tmp/data/userdata.ext4"),
            system_efs: Some(PathBuf::from("/tmp/cache/system.efs")),
            iso_fallback: None,
            kernel_path: Some(PathBuf::from("/tmp/cache/bzImage")),
            initrd_path: Some(PathBuf::from("/tmp/cache/initrd-gki61.img")),
            teto_overlay: Some(PathBuf::from("/tmp/cache/teto-overlay.img")),
            gapps_image: None,
            audio_device: AudioDeviceKind::VirtioSound,
            adb_enabled,
            adb_port: 5565,
            host_refresh_hz: None,
            enable_cpu_pm: false,
            extra_cmdline: Vec::new(),
        }
    }

    #[test]
    fn android17_uses_venus_and_four_ordered_disks() {
        let mut spec = sample_spec(RendererMode::MesaVenus, false);
        spec.settings.android_api_level = 37;
        spec.gapps_image = Some("/tmp/cache/a17-gapps.img".into());
        let cmd = build_qemu_command(&spec).unwrap();
        let drives: Vec<_> = cmd
            .args
            .iter()
            .filter(|s| s.starts_with("virtio-blk-pci"))
            .collect();
        assert_eq!(drives.len(), 4);
        assert!(cmd.args.join(" ").contains("prealloc=on,prealloc-threads=6"));
        assert!(!cmd.args.iter().any(|arg| arg.starts_with("virtio-balloon")));
        for (drive, name) in drives
            .iter()
            .zip(["qp_data", "qp_sys", "qp_ov", "qp_gapps"])
        {
            assert!(drive.contains(&format!("drive={name},")));
        }
        let args = cmd.args.join(" ");
        for key in [
            "serial=UFS004TEST1",
            "QP_GAPPS=1",
            "QP_RAW_SYSTEM=1",
            "QP_VK=virtio",
            "androidboot.hardware=bliss_x86_64_tablet",
            "QP_PROFILE=rog_phone_5_a17",
            "date=11/01/2026",
            "ipv6=off",
            "venus=on",
            "QP_DISABLE_ADB=1",
        ] {
            assert!(args.contains(key), "missing {key}");
        }
        assert!(!args.contains("QP_DEV_ADB"));
        spec.adb_enabled = true;
        let dev = build_qemu_command(&spec).unwrap().args.join(" ");
        assert!(dev.contains("user,id=qp_net,hostfwd=tcp:127.0.0.1:"));
        assert!(dev.contains("-:5555,ipv6=off"));
        assert!(dev.contains("QP_DEV_ADB=1"));
        assert!(dev.contains("androidboot.adb.tcp.port=5555"));
        assert!(!dev.contains("QP_DISABLE_ADB"));
        spec.teto_overlay = None;
        assert!(build_qemu_command(&spec).is_err());
    }

    #[test]
    fn command_builder_enforces_gaming_invariants_without_adb() {
        let cmd = build_qemu_command(&sample_spec(RendererMode::MesaVenus, false)).expect("build");
        let joined = cmd.args.join(" ");

        assert!(joined.contains("q35,accel=kvm,kernel-irqchip=on,vmport=off,hpet=off,i8042=off,smm=off,mem-merge=off,dump-guest-core=off,smbus=off,sata=off,x-oem-id=ASUS,x-oem-table-id=LAHAINA,memory-backend=qp_ram"));
        assert!(joined.contains("-nodefaults -no-user-config -rtc base=utc,clock=host"));
        assert!(joined.contains("-global kvm-pit.lost_tick_policy=discard"));
        assert!(!joined.contains("-overcommit cpu-pm=on"));
        assert!(joined.contains("memory-backend-memfd,id=qp_ram,size=6144M,share=on,"));
        if joined.contains("hugetlb=on") {
            assert!(joined.contains("dump=off,prealloc=on,prealloc-threads=6"));
        } else {
            assert!(joined.contains("dump=off,prealloc=off"));
            assert!(!joined.contains("prealloc-threads"));
            assert!(joined.contains("-device virtio-balloon-pci,free-page-reporting=on"));
        }
        assert!(joined.contains("virtio-gpu-gl-pci,packed=on,disable-legacy=on,edid=off,xres=1600,yres=900,blob=on,ioeventfd=on,venus=on,hostmem=2G,max_hostmem=2G"));
        assert!(joined.contains("dbus,p2p=yes,gl=on,rendernode=/dev/dri/renderD129"));
        assert!(joined.contains("virtio-multitouch-pci,packed=on,disable-legacy=on,serial=FTS3528A01"));
        assert!(!joined.contains("virtio-tablet-pci"));
        assert!(joined.contains("virtio-keyboard-pci,packed=on,disable-legacy=on,serial=GPIOKEYS01"));
        assert!(joined.contains("virtio-rng-pci"));
        assert!(joined.contains("virtio-sound-pci,packed=on,disable-legacy=on,audiodev=qp_audio,streams=1"));
        assert!(cmd
            .env
            .iter()
            .any(|(k, v)| k == "VK_LOADER_LAYERS_DISABLE" && v == "all"));
        assert!(joined.contains("8250.nr_uarts=1"));
        assert!(joined.contains("loglevel=3 mitigations=off audit=0 skew_tick=1 nowatchdog nmi_watchdog=0 kfence.sample_interval=0 transparent_hugepage=madvise tsc=reliable clocksource=tsc"));
        assert!(joined.contains("GRALLOC=minigbm_gbm_mesa"));
        assert!(joined.contains("GRALLOC4_MINIGBM=1"));
        assert!(joined.contains("QP_DISABLE_ADB=1"));
        assert!(!joined.contains("QP_DEV_ADB=1"));
        assert!(joined.contains("-cpu host,+invtsc,+kvmclock,+kvm-steal-time,+kvm-pv-eoi,+kvm-pv-unhalt,+kvm-pv-tlb-flush,+kvm-pv-ipi,+kvm-poll-control,+kvm-pv-sched-yield"));
        assert!(!joined.contains("kvm=off,-hypervisor"));
        assert!(joined.contains("mac=ac:37:43:"));
        assert!(!joined.contains("52:54:00"));
        assert!(joined.contains("iothread,id=io_data,aio-max-batch=128"));
        assert!(joined.contains("iothread,id=io_ro,poll-max-ns=0"));
        assert!(joined.contains("id=qp_data,if=none,file=/tmp/data/userdata.ext4,format=raw,cache=writeback,aio=io_uring,discard=unmap,detect-zeroes=unmap"));
        assert!(joined.contains("virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_data,iothread=io_data,num-queues=4,logical_block_size=4096,physical_block_size=4096,discard_granularity=4096,serial=UFS001TEST1"));
        assert!(joined.contains("virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_sys,iothread=io_ro,num-queues=2,serial=UFS002TEST1"));
        assert!(joined.contains("virtio-blk-pci,packed=on,disable-legacy=on,drive=qp_ov,iothread=io_ro,num-queues=1,serial=UFS003TEST1"));
        assert!(joined.contains("virtio-net-pci,packed=on,disable-legacy=on,netdev=qp_net,mac=ac:37:43:"));
        assert!(joined.contains("QP_PROFILE=rog_phone_5_a13"));
        assert!(joined.contains("QP_CARRIER=310260"));
        assert!(joined.contains("QP_SERIAL="));
        assert!(joined.contains("id=qp_ov,if=none,readonly=on,file=/tmp/cache/teto-overlay.img"));
        assert!(joined.contains("QP_BRIDGE=teto"));
        assert!(joined.contains("QP_BRIDGE_RULES=default64:teto,com.axlebolt.standoff2:ndk"));
        assert!(joined.contains("QP_TARGET_FPS=240"));
        assert!(joined.contains("QP_AUDIO_VOLUME=80"));
        assert!(joined.contains("video=Virtual-1:1600x900MR@240"));
        assert!(joined.contains("-device virtio-serial-pci,packed=on,disable-legacy=on,id=qp_vserial"));
        assert!(joined.contains("-chardev socket,id=qp_ctrl,path=/tmp/run/test1/ctrl.sock,server=on,wait=off"));
        assert!(joined.contains("-device virtserialport,bus=qp_vserial.0,chardev=qp_ctrl,name=qemuplay.ctrl"));
        assert!(joined.contains("-chardev socket,id=qp_serial,path=/tmp/run/test1/serial.sock,server=on,wait=off,logfile=/tmp/run/test1/serial.log,logappend=off"));
        assert!(joined.contains("-serial chardev:qp_serial"));
        assert!(!joined.contains("hostfwd"));
        assert!(!joined.contains("androidboot.adb.tcp.port"));

        // With teto_overlay present, dual-bridge stays active with default64:ndk so per-game rules still apply.
        let mut ndk_spec = sample_spec(RendererMode::VirGl, false);
        ndk_spec.settings.native_bridge = NativeBridgeMode::NdkTranslation;
        ndk_spec.enable_cpu_pm = true;
        let ndk_joined = build_qemu_command(&ndk_spec).expect("ndk").args.join(" ");
        if !has_enough_2m_hugepages(6144) {
            assert!(ndk_joined.contains("memory-backend-ram,id=qp_ram,size=6144M,merge=off,dump=off,prealloc=off"));
        }
        assert!(ndk_joined.contains("-overcommit cpu-pm=on"));
        assert!(ndk_joined.contains("+kvm-hint-dedicated"));
        assert!(ndk_joined.contains("QP_BRIDGE=teto"));
        assert!(ndk_joined.contains("QP_BRIDGE_RULES=default64:ndk,com.axlebolt.standoff2:ndk"));
        assert!(ndk_joined.contains("id=qp_ov"));

        // Opt-in hide_hypervisor clears CPUID hypervisor bit (-hypervisor) while keeping KVM PV flags active.
        let mut stealth_spec = sample_spec(RendererMode::VirGl, false);
        stealth_spec.settings.hide_hypervisor = true;
        let stealth_joined = build_qemu_command(&stealth_spec).expect("stealth").args.join(" ");
        assert!(stealth_joined.contains("-cpu host,+invtsc,+kvmclock,+kvm-steal-time,+kvm-pv-eoi,+kvm-pv-unhalt,+kvm-pv-tlb-flush,+kvm-pv-ipi,+kvm-poll-control,+kvm-pv-sched-yield,-hypervisor"));
        assert!(!stealth_joined.contains("kvm=off"));

        // Enabling microphone input keeps the default duplex virtio-sound stream count.
        let mut mic_spec = sample_spec(RendererMode::VirGl, false);
        mic_spec.settings.audio.input_device = "default".to_string();
        let mic_joined = build_qemu_command(&mic_spec).expect("mic").args.join(" ");
        assert!(mic_joined.contains("virtio-sound-pci,packed=on,disable-legacy=on,audiodev=qp_audio"));
        assert!(!mic_joined.contains("virtio-sound-pci,packed=on,disable-legacy=on,audiodev=qp_audio,streams=1"));

        // Only without teto_overlay does it fall back to legacy QP_BRIDGE=ndk.
        let mut legacy_spec = sample_spec(RendererMode::VirGl, false);
        legacy_spec.teto_overlay = None;
        let legacy_joined = build_qemu_command(&legacy_spec)
            .expect("legacy")
            .args
            .join(" ");
        assert!(legacy_joined.contains("QP_BRIDGE=ndk"));
        assert!(!legacy_joined.contains("id=qp_ov"));
    }

    #[test]
    fn command_builder_handles_all_renderers_and_adb_enabled() {
        let virgl = build_qemu_command(&sample_spec(RendererMode::VirGl, true)).expect("virgl");
        let virgl_joined = virgl.args.join(" ");
        assert!(virgl_joined.contains("packed=on,disable-legacy=on,edid=off,xres=1600,yres=900,blob=on,ioeventfd=on,hostmem=2G,max_hostmem=2G"));
        assert!(!virgl_joined.contains("venus=on"));
        assert!(virgl_joined.contains("GRALLOC4_MINIGBM=1"));
        assert!(virgl_joined.contains("hostfwd=tcp:127.0.0.1:5565-:5555"));
        assert!(virgl_joined.contains("androidboot.adb.tcp.port=5555"));
        assert!(virgl_joined.contains("QP_DEV_ADB=1"));
        assert!(!virgl_joined.contains("QP_DISABLE_ADB=1"));

        let ruta =
            build_qemu_command(&sample_spec(RendererMode::RutabagaVulkan, false)).expect("rutabaga");
        assert!(ruta
            .args
            .join(" ")
            .contains("virtio-gpu-rutabaga-pci,packed=on,disable-legacy=on,edid=off,xres=1600,yres=900,blob=on,ioeventfd=on,gfxstream-vulkan=on,hostmem=2G,max_hostmem=2G,wsi=surfaceless"));

        let mut efs_and_iso = sample_spec(RendererMode::MesaVenus, false);
        efs_and_iso.iso_fallback = Some(PathBuf::from("/tmp/cache/bliss.iso"));
        let efs_iso_joined = build_qemu_command(&efs_and_iso)
            .expect("efs+iso")
            .args
            .join(" ");
        assert!(efs_iso_joined.contains(",sata=off"));

        let mut sw_spec = sample_spec(RendererMode::Software, false);
        sw_spec.gpu = None;
        sw_spec.audio_device = AudioDeviceKind::IntelHda;
        sw_spec.system_efs = None;
        sw_spec.teto_overlay = None;
        sw_spec.iso_fallback = Some(PathBuf::from("/tmp/cache/bliss.iso"));
        let sw = build_qemu_command(&sw_spec).expect("software");
        let sw_joined = sw.args.join(" ");
        if !has_enough_2m_hugepages(6144) {
            assert!(sw_joined.contains("memory-backend-ram,id=qp_ram,size=6144M,merge=off,dump=off,prealloc=off"));
        }
        assert!(!sw_joined.contains(",sata=off"));
        assert!(!sw_joined.contains("iothread,id=io_ro"));
        assert!(sw_joined.contains("virtio-gpu-pci,edid=off,xres=1600,yres=900"));
        assert!(sw_joined.contains("dbus,p2p=yes,gl=off"));
        assert!(!sw_joined.contains("rendernode="));
        assert!(sw_joined.contains("intel-hda"));
        assert!(sw_joined.contains("hda-duplex,audiodev=qp_audio"));
        assert!(sw_joined.contains("media=cdrom"));
        assert!(!sw.env.iter().any(|(k, _)| k == "VK_LOADER_LAYERS_DISABLE"));
    }

    #[test]
    fn command_builder_emits_sanitized_smbios_identity() {
        // Default preset resolves to ROG Phone 5 (Android 13) SMBIOS tables without QEMU/BOCHS/Standard PC.
        let preset_cmd =
            build_qemu_command(&sample_spec(RendererMode::MesaVenus, false)).expect("preset");
        let type0 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=0,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=0");
        let type1 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=1,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=1");
        let type2 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=2,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=2");
        let type3 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=3,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=3");
        let type4 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=4,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=4");
        let type17 = preset_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=17,"))
            .map(|w| w[1].as_str())
            .expect("smbios type=17");
        assert_eq!(type0, "type=0,vendor=asus,version=33.0210.0210.242-0,date=05/05/2023");
        assert!(type1.starts_with("type=1,manufacturer=asus,product=ASUS_I005DA,version=1.0,serial="));
        assert!(type1.ends_with(",family=Snapdragon"));
        assert!(type2.starts_with("type=2,manufacturer=asus,product=lahaina,version=1.0,serial=MB"));
        assert!(type3.starts_with("type=3,manufacturer=asus,version=1.0,serial=CH"));
        assert_eq!(
            type4,
            "type=4,sock_pfx=CPU,manufacturer=Qualcomm,version=SM8350,max-speed=2840,current-speed=2840"
        );
        assert!(type17.starts_with("type=17,loc_pfx=DIMM,bank=BANK0,manufacturer=Samsung,serial=DM"));
        assert!(!preset_cmd.args.join(" ").contains("Standard PC"));

        // Custom profile strips commas and control characters; empty fields fall back to Google/Pixel Tablet/tangorpro.
        let mut custom_spec = sample_spec(RendererMode::MesaVenus, false);
        custom_spec.settings.device_profile.mode = DeviceProfileMode::Custom;
        custom_spec.settings.device_profile.manufacturer = "Acme,Corp\n\x07".to_string();
        custom_spec.settings.device_profile.model = "Phone,Pro\t9".to_string();
        custom_spec.settings.device_profile.brand = "  ".to_string();
        let custom_cmd = build_qemu_command(&custom_spec).expect("custom");
        let c1 = custom_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=1,"))
            .map(|w| w[1].as_str())
            .expect("custom smbios type=1");
        let c2 = custom_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=2,"))
            .map(|w| w[1].as_str())
            .expect("custom smbios type=2");
        assert!(c1.starts_with("type=1,manufacturer=AcmeCorp,product=PhonePro9,version=1.0,serial="));
        assert!(c2.starts_with("type=2,manufacturer=AcmeCorp,product=tangorpro,version=1.0,serial=MB"));
        assert_eq!(c1.matches(',').count(), 5);
        assert_eq!(c2.matches(',').count(), 4);

        // Fully empty custom profile defaults to Google / Pixel Tablet / tangorpro.
        let mut empty_spec = sample_spec(RendererMode::MesaVenus, false);
        empty_spec.settings.device_profile.mode = DeviceProfileMode::Custom;
        empty_spec.settings.device_profile.manufacturer.clear();
        empty_spec.settings.device_profile.model.clear();
        empty_spec.settings.device_profile.brand.clear();
        let empty_cmd = build_qemu_command(&empty_spec).expect("empty");
        let e1 = empty_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=1,"))
            .map(|w| w[1].as_str())
            .expect("empty smbios type=1");
        let e2 = empty_cmd
            .args
            .windows(2)
            .find(|w| w[0] == "-smbios" && w[1].starts_with("type=2,"))
            .map(|w| w[1].as_str())
            .expect("empty smbios type=2");
        assert!(e1.starts_with("type=1,manufacturer=Google,product=Pixel Tablet,version=1.0,serial="));
        assert!(e2.starts_with("type=2,manufacturer=Google,product=tangorpro,version=1.0,serial=MB"));
    }

    #[test]
    fn display_target_fps_respects_tiers_and_vsync() {
        assert_eq!(resolve_display_target_fps(120, false, false, false, Some(240)), 60);
        assert_eq!(resolve_display_target_fps(1000, false, true, false, Some(240)), 60);
        assert_eq!(resolve_display_target_fps(1000, true, false, false, None), 240);
        assert_eq!(resolve_display_target_fps(1000, true, false, false, Some(240)), 240);
        assert_eq!(resolve_display_target_fps(240, true, false, true, Some(144)), 144);
        assert_eq!(resolve_display_target_fps(240, true, false, false, Some(144)), 240);
        assert_eq!(resolve_display_target_fps(144, true, false, false, Some(240)), 144);
        assert_eq!(resolve_display_target_fps(60, true, false, false, Some(240)), 60);
        assert_eq!(resolve_display_target_fps(1000, true, true, false, Some(240)), 1000);
        assert_eq!(resolve_display_target_fps(1000, true, true, true, Some(240)), 1000);
        assert_eq!(resolve_display_target_fps(1200, true, true, false, Some(240)), 1000);
        assert_eq!(resolve_display_target_fps(0, true, true, false, Some(240)), 1);
        assert_eq!(escape_qemu_opt_value("/tmp/a,b/disk.img"), "/tmp/a,,b/disk.img");

        let mut spec = sample_spec(RendererMode::VirGl, false);
        spec.settings.fps_cap = 1000;
        spec.settings.high_fps_enabled = true;
        spec.settings.ultra_high_fps_enabled = false;
        spec.host_refresh_hz = Some(240);
        let cmd_high = build_qemu_command(&spec).expect("build");
        let joined_high = cmd_high.args.join(" ");
        assert!(joined_high.contains("video=Virtual-1:1600x900MR@240"));
        assert!(joined_high.contains("QP_TARGET_FPS=240"));
        assert!(cmd_high.env.iter().any(|(k, v)| k == "QP_AUDIO_PROFILE" && v == "standard"));
        assert!(cmd_high.env.iter().any(|(k, v)| k == "QP_AUDIO_PROFILE_FILE" && v.ends_with("/audio_profile")));

        spec.settings.ultra_high_fps_enabled = true;
        spec.settings.audio.profile = qp_core::models::AudioProfile::Footsteps;
        let cmd_ultra = build_qemu_command(&spec).expect("build");
        let joined_ultra = cmd_ultra.args.join(" ");
        assert!(joined_ultra.contains("video=Virtual-1:1600x900MR@1000"));
        assert!(joined_ultra.contains("QP_TARGET_FPS=1000"));
        assert!(cmd_ultra.env.iter().any(|(k, v)| k == "QP_AUDIO_PROFILE" && v == "footsteps"));
    }

    #[test]
    fn resolve_audiodev_arg_falls_back_when_pipewire_unavailable() {
        let base = std::env::temp_dir().join(format!(
            "qp_audiodev_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let empty = base.join("empty");
        let pw_dir = base.join("pw");
        let pa_dir = base.join("pa");
        std::fs::create_dir_all(&empty).expect("mkdir empty");
        std::fs::create_dir_all(&pw_dir).expect("mkdir pw");
        std::fs::create_dir_all(pa_dir.join("pulse")).expect("mkdir pa");
        std::fs::write(pw_dir.join("pipewire-0"), b"").expect("touch pw");
        std::fs::write(pa_dir.join("pulse/native"), b"").expect("touch pa");

        let expected_pw = "pipewire,id=qp_audio,timer-period=5000,out.mixing-engine=on,out.fixed-settings=on,out.frequency=48000,out.channels=2,out.latency=40000,out.buffer-length=40000";
        assert_eq!(
            resolve_audiodev_arg_from_env(Some(&pw_dir), Some(&empty), None),
            expected_pw
        );
        assert_eq!(
            resolve_audiodev_arg_from_env(None, Some(&pw_dir), None),
            expected_pw
        );
        assert_eq!(
            resolve_audiodev_arg_from_env(None, Some(&pa_dir), None),
            "pa,id=qp_audio"
        );
        assert_eq!(
            resolve_audiodev_arg_from_env(None, Some(&empty), Some("unix:/tmp/pa.sock")),
            "pa,id=qp_audio"
        );
        assert_eq!(
            resolve_audiodev_arg_from_env(None, Some(&empty), None),
            "none,id=qp_audio"
        );
        assert_eq!(
            resolve_audiodev_arg_from_env(None, None, None),
            "none,id=qp_audio"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn command_builder_wires_custom_qemu_and_lib_dir() {
        let base = std::env::temp_dir().join(format!(
            "qp_custom_qemu_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let mut spec = sample_spec(RendererMode::VirGl, false);
        spec.paths = AppPaths::with_base(
            base.join("cfg"),
            base.join("data"),
            base.join("cache"),
            base.join("run"),
        );
        let stock = build_qemu_command(&spec).expect("stock");
        assert_eq!(stock.program, PathBuf::from("qemu-system-x86_64"));
        assert!(!stock.env.iter().any(|(k, _)| k == "LD_LIBRARY_PATH"));
        assert!(!stock.args.join(" ").contains("QP_NATIVE_YUV=1"));

        let custom_bin = spec
            .paths
            .cache_dir
            .join(crate::provision::QEMUPLAY_QEMU_REL);
        let custom_lib = spec
            .paths
            .cache_dir
            .join(crate::provision::QEMUPLAY_LIB_REL);
        std::fs::create_dir_all(custom_bin.parent().expect("bin parent")).expect("mkdir bin");
        std::fs::create_dir_all(&custom_lib).expect("mkdir lib");
        std::fs::write(&custom_bin, b"qemu").expect("write bin");
        std::fs::write(custom_lib.join("libvirglrenderer.so.1"), b"so").expect("write so");

        let custom = build_qemu_command(&spec).expect("custom");
        assert_eq!(custom.program, custom_bin);
        if std::path::Path::new("/usr/share/qemu/bios-256k.bin").is_file() {
            assert!(custom.args.windows(2).any(|w| w[0] == "-L" && w[1] == "/usr/share/qemu"));
        }
        let ld = custom
            .env
            .iter()
            .find(|(k, _)| k == "LD_LIBRARY_PATH")
            .map(|(_, v)| v.as_str())
            .expect("LD_LIBRARY_PATH");
        assert!(
            ld == custom_lib.display().to_string()
                || ld.starts_with(&format!("{}:", custom_lib.display())),
            "unexpected LD_LIBRARY_PATH: {ld}"
        );
        let custom_joined = custom.args.join(" ");
        assert!(custom_joined.contains("QP_NATIVE_YUV=1"));
        assert!(custom_joined.contains("memory-backend-memfd,id=qp_ram,size=6144M,share=on,"));
        if has_passt_binary() {
            assert!(custom_joined.contains("passt,id=qp_net,tcp-ports=none,udp-ports=none"));
        } else {
            assert!(custom_joined.contains("user,id=qp_net"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
