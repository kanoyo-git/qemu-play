//! DRM render node enumeration, vendor-matched EGL/Vulkan env vars, and host capability probes.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Command;

use qp_core::models::{GpuInfo, GpuVendor};

use crate::{QemuError, QemuResult};

const DEFAULT_DRM_DIR: &str = "/sys/class/drm";
const DEFAULT_KVM_PATH: &str = "/dev/kvm";
const DEFAULT_CPUINFO_PATH: &str = "/proc/cpuinfo";
const DEFAULT_PCI_IDS_PATH: &str = "/usr/share/hwdata/pci.ids";

pub const NVIDIA_EGL_VENDOR_JSON: &str = "/usr/share/glvnd/egl_vendor.d/10_nvidia.json";
pub const MESA_EGL_VENDOR_JSON: &str = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
pub const NVIDIA_VK_ICD_JSON: &str = "/usr/share/vulkan/icd.d/nvidia_icd.json";
pub const RADEON_VK_ICD_JSON: &str = "/usr/share/vulkan/icd.d/radeon_icd.json";
pub const RADEON_VK_ICD_X86_64_JSON: &str = "/usr/share/vulkan/icd.d/radeon_icd.x86_64.json";
pub const INTEL_VK_ICD_JSON: &str = "/usr/share/vulkan/icd.d/intel_icd.json";
pub const INTEL_VK_ICD_X86_64_JSON: &str = "/usr/share/vulkan/icd.d/intel_icd.x86_64.json";

/// Minimum dedicated VRAM threshold used to distinguish AMD discrete GPUs from APU iGPUs.
const AMD_DISCRETE_VRAM_THRESHOLD_BYTES: u64 = 3 * 1024 * 1024 * 1024;
const AMD_APU_DISCRETE_VRAM_THRESHOLD_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Paths checked when pairing EGL/Vulkan ICD environment variables with a GPU vendor.
#[derive(Debug, Clone)]
pub struct IcdPaths {
    pub nvidia_egl: PathBuf,
    pub mesa_egl: PathBuf,
    pub nvidia_vk: PathBuf,
    pub radeon_vk: PathBuf,
    pub radeon_vk_alt: PathBuf,
    pub intel_vk: PathBuf,
    pub intel_vk_alt: PathBuf,
}

impl Default for IcdPaths {
    fn default() -> Self {
        Self {
            nvidia_egl: PathBuf::from(NVIDIA_EGL_VENDOR_JSON),
            mesa_egl: PathBuf::from(MESA_EGL_VENDOR_JSON),
            nvidia_vk: PathBuf::from(NVIDIA_VK_ICD_JSON),
            radeon_vk: PathBuf::from(RADEON_VK_ICD_JSON),
            radeon_vk_alt: PathBuf::from(RADEON_VK_ICD_X86_64_JSON),
            intel_vk: PathBuf::from(INTEL_VK_ICD_JSON),
            intel_vk_alt: PathBuf::from(INTEL_VK_ICD_X86_64_JSON),
        }
    }
}

/// Parsed `qemu-system-x86_64 --version` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QemuVersion {
    pub path: PathBuf,
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
    pub raw: String,
}

/// Summary of host virtualization and graphics readiness.
#[derive(Debug, Clone)]
pub struct HostCapabilities {
    pub kvm_accessible: bool,
    pub cpu_virtualization: bool,
    pub qemu_version: Option<QemuVersion>,
    pub gpus: Vec<GpuInfo>,
}

/// Scans `/sys/class/drm/renderD*` and returns detected GPUs sorted with preferred dGPUs first.
pub fn scan_drm_render_nodes() -> Vec<GpuInfo> {
    scan_drm_render_nodes_in(Path::new(DEFAULT_DRM_DIR), &IcdPaths::default())
}

/// Scans an arbitrary sysfs DRM directory (used by unit tests with synthetic fixtures).
pub fn scan_drm_render_nodes_in(drm_dir: &Path, icds: &IcdPaths) -> Vec<GpuInfo> {
    let entries = match fs::read_dir(drm_dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(?err, dir = %drm_dir.display(), "failed to read DRM sysfs directory");
            return Vec::new();
        }
    };

    let mut raw_nodes = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();
        if !name_str.starts_with("renderD") {
            continue;
        }
        let device_dir = entry.path().join("device");
        let vendor_id = match read_hex_u16(&device_dir.join("vendor")) {
            Some(id) => id,
            None => continue,
        };
        let device_id = read_hex_u16(&device_dir.join("device")).unwrap_or(0);
        let uevent = fs::read_to_string(device_dir.join("uevent")).unwrap_or_default();
        let driver = parse_uevent_field(&uevent, "DRIVER").unwrap_or_default();
        let vendor = GpuVendor::from_pci_vendor_id(vendor_id);
        let is_discrete = detect_is_discrete(vendor, device_id, &device_dir);
        let supports_vulkan = match vendor {
            GpuVendor::Nvidia => icds.nvidia_vk.exists(),
            GpuVendor::Amd => icds.radeon_vk.exists() || icds.radeon_vk_alt.exists(),
            GpuVendor::Intel => icds.intel_vk.exists() || icds.intel_vk_alt.exists(),
            GpuVendor::Unknown => false,
        };
        let name = lookup_gpu_name(vendor, vendor_id, device_id);

        raw_nodes.push(GpuInfo {
            vendor,
            vendor_id,
            device_id,
            name,
            render_node: PathBuf::from("/dev/dri").join(name_str.as_ref()),
            driver,
            supports_vulkan,
            supports_astc_hw: false,
            is_discrete,
        });
    }

    raw_nodes.sort_by(|a, b| compare_gpu_priority(a, b, true));
    raw_nodes
}

/// Picks the best GPU from `gpus`, ranking discrete GPUs above integrated ones when
/// `prefer_dedicated` is true and integrated GPUs first when `prefer_dedicated` is false
/// (with vendor tie-break NVIDIA > AMD > Intel > Unknown).
pub fn select_gpu(gpus: &[GpuInfo], prefer_dedicated: bool) -> Option<&GpuInfo> {
    gpus.iter()
        .min_by(|a, b| compare_gpu_priority(a, b, prefer_dedicated))
}

/// Returns EGL/Vulkan/VBlank environment variables strictly matched to the selected GPU vendor.
///
/// Pairing mismatched vendor libraries (for example AMD `renderD128` with NVIDIA's `10_nvidia.json`)
/// crashes QEMU in `libEGL` with SIGSEGV.
pub fn vendor_env_vars(gpu: &GpuInfo) -> Vec<(&'static str, &'static str)> {
    vendor_env_vars_for_mode(gpu, false)
}

/// Returns vendor-matched EGL/Vulkan/VBlank env vars honoring the instance `vsync_enabled` setting.
pub fn vendor_env_vars_for_mode(
    gpu: &GpuInfo,
    vsync_enabled: bool,
) -> Vec<(&'static str, &'static str)> {
    vendor_env_vars_with_icds_mode(gpu, &IcdPaths::default(), vsync_enabled)
}

/// Vendor env matcher parameterized over ICD paths for deterministic testing.
pub fn vendor_env_vars_with_icds(
    gpu: &GpuInfo,
    icds: &IcdPaths,
) -> Vec<(&'static str, &'static str)> {
    vendor_env_vars_with_icds_mode(gpu, icds, false)
}

pub fn vendor_env_vars_with_icds_mode(
    gpu: &GpuInfo,
    icds: &IcdPaths,
    vsync_enabled: bool,
) -> Vec<(&'static str, &'static str)> {
    let nv_vblank = if vsync_enabled { "1" } else { "0" };
    let mesa_vblank = if vsync_enabled { "3" } else { "0" };
    match gpu.vendor {
        GpuVendor::Nvidia => {
            let mut vars = vec![
                ("__NV_PRIME_RENDER_OFFLOAD", "1"),
                ("__GLX_VENDOR_LIBRARY_NAME", "nvidia"),
            ];
            if icds.nvidia_egl.exists() {
                vars.push(("__EGL_VENDOR_LIBRARY_FILENAMES", NVIDIA_EGL_VENDOR_JSON));
            }
            if icds.nvidia_vk.exists() {
                vars.push(("VK_ICD_FILENAMES", NVIDIA_VK_ICD_JSON));
                vars.push(("VK_DRIVER_FILES", NVIDIA_VK_ICD_JSON));
            }
            vars.push(("__GL_SYNC_TO_VBLANK", nv_vblank));
            vars.push(("__GL_THREADED_OPTIMIZATIONS", "1"));
            vars.push(("__GL_SHADER_DISK_CACHE", "1"));
            vars.push(("__GL_SHADER_DISK_CACHE_SKIP_CLEANUP", "1"));
            vars.push(("__GL_SHADER_DISK_CACHE_SIZE", "2147483648"));
            vars.push(("VK_LOADER_LAYERS_DISABLE", "all"));
            vars
        }
        GpuVendor::Amd => {
            let mut vars = Vec::new();
            if icds.mesa_egl.exists() {
                vars.push(("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR_JSON));
            }
            if icds.radeon_vk.exists() {
                vars.push(("VK_ICD_FILENAMES", RADEON_VK_ICD_JSON));
                vars.push(("VK_DRIVER_FILES", RADEON_VK_ICD_JSON));
            } else if icds.radeon_vk_alt.exists() {
                vars.push(("VK_ICD_FILENAMES", RADEON_VK_ICD_X86_64_JSON));
                vars.push(("VK_DRIVER_FILES", RADEON_VK_ICD_X86_64_JSON));
            }
            vars.push(("vblank_mode", mesa_vblank));
            vars.push(("mesa_glthread", "true"));
            vars.push(("MESA_SHADER_CACHE_DISABLE", "false"));
            vars.push(("MESA_SHADER_CACHE_MAX_SIZE", "2G"));
            vars.push(("VK_LOADER_LAYERS_DISABLE", "all"));
            vars
        }
        GpuVendor::Intel => {
            let mut vars = Vec::new();
            if icds.mesa_egl.exists() {
                vars.push(("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR_JSON));
            }
            if icds.intel_vk.exists() {
                vars.push(("VK_ICD_FILENAMES", INTEL_VK_ICD_JSON));
                vars.push(("VK_DRIVER_FILES", INTEL_VK_ICD_JSON));
            } else if icds.intel_vk_alt.exists() {
                vars.push(("VK_ICD_FILENAMES", INTEL_VK_ICD_X86_64_JSON));
                vars.push(("VK_DRIVER_FILES", INTEL_VK_ICD_X86_64_JSON));
            }
            vars.push(("vblank_mode", mesa_vblank));
            vars.push(("mesa_glthread", "true"));
            vars.push(("MESA_SHADER_CACHE_DISABLE", "false"));
            vars.push(("MESA_SHADER_CACHE_MAX_SIZE", "2G"));
            vars.push(("VK_LOADER_LAYERS_DISABLE", "all"));
            vars
        }
        GpuVendor::Unknown => vec![
            ("__GL_SYNC_TO_VBLANK", nv_vblank),
            ("vblank_mode", mesa_vblank),
            ("VK_LOADER_LAYERS_DISABLE", "all"),
        ],
    }
}

/// Returns `true` when `gpu` is an AMD render node whose exported DMABUFs must be forced linear
/// because active host display outputs are driven by a different GPU vendor (for example NVIDIA).
/// Without linear export + explicit modifier, AMD `radeonsi` exports implicit tiled buffers
/// (`DRM_FORMAT_MOD_INVALID`) that cross-GPU NVIDIA EGL samples as black.
pub fn needs_amd_cross_gpu_linear_dmabuf(gpu: &GpuInfo) -> bool {
    needs_amd_cross_gpu_linear_dmabuf_in(gpu, Path::new(DEFAULT_DRM_DIR))
}

pub(crate) fn needs_amd_cross_gpu_linear_dmabuf_in(gpu: &GpuInfo, drm_dir: &Path) -> bool {
    if gpu.vendor != GpuVendor::Amd {
        return false;
    }
    let Ok(entries) = fs::read_dir(drm_dir) else {
        return false;
    };
    let mut saw_other_vendor = false;
    let mut saw_amd = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some((card_name, _conn)) = name_str.split_once('-') else {
            continue;
        };
        if !card_name.starts_with("card") {
            continue;
        }
        let Ok(status) = fs::read_to_string(entry.path().join("status")) else {
            continue;
        };
        if status.trim() != "connected" {
            continue;
        }
        let Some(vendor_id) = read_hex_u16(&drm_dir.join(card_name).join("device/vendor")) else {
            continue;
        };
        match GpuVendor::from_pci_vendor_id(vendor_id) {
            GpuVendor::Amd => saw_amd = true,
            GpuVendor::Unknown => {}
            _ => saw_other_vendor = true,
        }
    }
    saw_other_vendor && !saw_amd
}

/// Checks whether `/dev/kvm` exists and can be opened for read/write by the current user.
pub fn check_kvm_accessible() -> QemuResult<bool> {
    check_kvm_path(Path::new(DEFAULT_KVM_PATH))
}

fn check_kvm_path(path: &Path) -> QemuResult<bool> {
    if !path.exists() {
        return Ok(false);
    }
    match OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => Ok(false),
        Err(err) => Err(QemuError::KvmUnavailable {
            reason: err.to_string(),
        }),
    }
}

/// Locates `qemu-system-x86_64` on `PATH` and parses its version string with a 3-second timeout.
pub fn check_qemu_available() -> QemuResult<QemuVersion> {
    let path = which::which("qemu-system-x86_64").map_err(|_| QemuError::QemuNotFound)?;
    let mut child = Command::new(&path)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| QemuError::QemuProbeFailed {
            detail: err.to_string(),
        })?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(QemuError::QemuProbeFailed {
                    detail: "qemu --version timed out after 3s".to_string(),
                });
            }
            Err(err) => {
                return Err(QemuError::QemuProbeFailed {
                    detail: err.to_string(),
                });
            }
        }
    };
    let output = child.wait_with_output().map_err(|err| QemuError::QemuProbeFailed {
        detail: err.to_string(),
    })?;
    if !status.success() {
        return Err(QemuError::QemuProbeFailed {
            detail: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    let raw = String::from_utf8_lossy(&output.stdout).into_owned();
    parse_qemu_version(&path, &raw)
}

/// Parses `QEMU emulator version X.Y.Z` output.
pub fn parse_qemu_version(path: &Path, raw: &str) -> QemuResult<QemuVersion> {
    let first_line = raw.lines().next().unwrap_or("").trim();
    let version_token = first_line
        .split_whitespace()
        .find(|tok| {
            let mut parts = tok.split('.');
            matches!(
                (parts.next(), parts.next()),
                (Some(a), Some(b)) if a.chars().all(|c| c.is_ascii_digit()) && b.chars().all(|c| c.is_ascii_digit())
            )
        })
        .ok_or_else(|| QemuError::QemuProbeFailed {
            detail: format!("unrecognized version output: {first_line}"),
        })?;

    let mut nums = version_token
        .trim_end_matches(|c: char| !c.is_ascii_digit())
        .split('.');
    let major = nums
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| QemuError::QemuProbeFailed {
            detail: format!("invalid major version in '{version_token}'"),
        })?;
    let minor = nums
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| QemuError::QemuProbeFailed {
            detail: format!("invalid minor version in '{version_token}'"),
        })?;
    let patch = nums
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);

    Ok(QemuVersion {
        path: path.to_path_buf(),
        major,
        minor,
        patch,
        raw: first_line.to_string(),
    })
}

/// Checks `/proc/cpuinfo` flags for Intel `vmx` or AMD `svm` virtualization extensions.
pub fn check_cpu_virtualization() -> QemuResult<bool> {
    let content = fs::read_to_string(DEFAULT_CPUINFO_PATH)
        .map_err(|err| QemuError::io_path(DEFAULT_CPUINFO_PATH, err))?;
    Ok(cpuinfo_has_virtualization(&content))
}

fn cpuinfo_has_virtualization(cpuinfo: &str) -> bool {
    cpuinfo.lines().any(|line| {
        if let Some((key, val)) = line.split_once(':') {
            if key.trim() == "flags" {
                return val
                    .split_whitespace()
                    .any(|flag| flag == "vmx" || flag == "svm");
            }
        }
        false
    })
}

/// Runs all host capability probes (KVM, CPU virtualization, QEMU version, DRM GPUs).
pub fn probe_host_capabilities() -> HostCapabilities {
    let kvm_accessible = check_kvm_accessible().unwrap_or_else(|err| {
        tracing::warn!(?err, "failed to probe /dev/kvm");
        false
    });
    let cpu_virtualization = check_cpu_virtualization().unwrap_or_else(|err| {
        tracing::warn!(?err, "failed to probe /proc/cpuinfo");
        false
    });
    let qemu_version = match check_qemu_available() {
        Ok(ver) => Some(ver),
        Err(err) => {
            tracing::warn!(?err, "qemu-system-x86_64 probe failed");
            None
        }
    };
    let gpus = scan_drm_render_nodes();
    HostCapabilities {
        kvm_accessible,
        cpu_virtualization,
        qemu_version,
        gpus,
    }
}

fn compare_gpu_priority(a: &GpuInfo, b: &GpuInfo, prefer_dedicated: bool) -> Ordering {
    let discrete_ord = if prefer_dedicated {
        b.is_discrete.cmp(&a.is_discrete)
    } else {
        a.is_discrete.cmp(&b.is_discrete)
    };
    discrete_ord
        .then_with(|| vendor_rank(a.vendor).cmp(&vendor_rank(b.vendor)))
        .then_with(|| a.render_node.cmp(&b.render_node))
}

fn vendor_rank(vendor: GpuVendor) -> u8 {
    match vendor {
        GpuVendor::Nvidia => 0,
        GpuVendor::Amd => 1,
        GpuVendor::Intel => 2,
        GpuVendor::Unknown => 3,
    }
}

fn detect_is_discrete(vendor: GpuVendor, device_id: u16, device_dir: &Path) -> bool {
    match vendor {
        GpuVendor::Nvidia => true,
        GpuVendor::Amd => {
            if let Some(vram) = read_decimal_u64(&device_dir.join("mem_info_vram_total")) {
                if let Some(gtt) = read_decimal_u64(&device_dir.join("mem_info_gtt_total")) {
                    // Integrated AMD APUs expose large UMA GTT pools relative to reserved VRAM.
                    vram >= AMD_APU_DISCRETE_VRAM_THRESHOLD_BYTES && vram > gtt / 2
                } else {
                    vram >= AMD_DISCRETE_VRAM_THRESHOLD_BYTES
                }
            } else {
                false
            }
        }
        GpuVendor::Intel => matches!(device_id, 0x5690..=0x56cf | 0xe200..=0xe2ff),
        GpuVendor::Unknown => false,
    }
}

fn read_hex_u16(path: &Path) -> Option<u16> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim().trim_start_matches("0x").trim_start_matches("0X");
    u16::from_str_radix(trimmed, 16).ok()
}

fn read_decimal_u64(path: &Path) -> Option<u64> {
    let raw = fs::read_to_string(path).ok()?;
    raw.trim().parse::<u64>().ok()
}

fn parse_uevent_field(uevent: &str, key: &str) -> Option<String> {
    uevent.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        if k.trim() == key {
            Some(v.trim().to_string())
        } else {
            None
        }
    })
}

fn lookup_gpu_name(vendor: GpuVendor, vendor_id: u16, device_id: u16) -> String {
    if let Some(name) = lookup_pci_id_name(Path::new(DEFAULT_PCI_IDS_PATH), vendor_id, device_id) {
        return name;
    }
    let prefix = match vendor {
        GpuVendor::Nvidia => "NVIDIA",
        GpuVendor::Amd => "AMD",
        GpuVendor::Intel => "Intel",
        GpuVendor::Unknown => "GPU",
    };
    format!("{prefix} ({vendor_id:04x}:{device_id:04x})")
}

fn lookup_pci_id_name(pci_ids: &Path, vendor_id: u16, device_id: u16) -> Option<String> {
    let content = fs::read_to_string(pci_ids).ok()?;
    let target_vendor = format!("{vendor_id:04x}");
    let target_device = format!("{device_id:04x}");
    let mut in_vendor = false;
    let mut vendor_label: Option<String> = None;
    let mut device_map: BTreeMap<String, String> = BTreeMap::new();

    for line in content.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !line.starts_with('\t') {
            if in_vendor {
                break;
            }
            if let Some(rest) = line.strip_prefix(&target_vendor) {
                if rest.starts_with(' ') || rest.starts_with('\t') {
                    in_vendor = true;
                    vendor_label = Some(rest.trim().to_string());
                }
            }
        } else if in_vendor && !line.starts_with("\t\t") {
            let trimmed = line.trim_start_matches('\t');
            if let Some((dev_hex, label)) = trimmed.split_once(char::is_whitespace) {
                if dev_hex.eq_ignore_ascii_case(&target_device) {
                    let clean = extract_marketing_name(label.trim());
                    return Some(match vendor_label {
                        Some(ref v) if !clean.to_ascii_lowercase().contains("nvidia")
                            && !clean.to_ascii_lowercase().contains("amd")
                            && !clean.to_ascii_lowercase().contains("intel") =>
                        {
                            format!("{} {clean}", short_vendor(v))
                        }
                        _ => clean,
                    });
                }
                device_map.insert(dev_hex.to_ascii_lowercase(), label.trim().to_string());
            }
        }
    }
    vendor_label
}

fn short_vendor(vendor_label: &str) -> &str {
    let lower = vendor_label.to_ascii_lowercase();
    if lower.contains("nvidia") {
        "NVIDIA"
    } else if lower.contains("advanced micro devices") || lower.contains("amd") {
        "AMD"
    } else if lower.contains("intel") {
        "Intel"
    } else {
        vendor_label
    }
}

fn extract_marketing_name(raw: &str) -> String {
    if let (Some(start), Some(end)) = (raw.find('['), raw.rfind(']')) {
        if end > start + 1 {
            return raw[start + 1..end].to_string();
        }
    }
    raw.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn make_gpu(vendor: GpuVendor, vendor_id: u16, device_id: u16, is_discrete: bool, node: &str) -> GpuInfo {
        GpuInfo {
            vendor,
            vendor_id,
            device_id,
            name: "Test GPU".to_string(),
            render_node: PathBuf::from(node),
            driver: "test".to_string(),
            supports_vulkan: true,
            supports_astc_hw: false,
            is_discrete,
        }
    }

    #[test]
    fn vendor_env_never_pairs_amd_or_intel_with_nvidia_icd() {
        let tmp = tempdir().expect("tempdir");
        let fake_radeon = tmp.path().join("radeon_icd.json");
        let fake_intel = tmp.path().join("intel_icd.json");
        let fake_nv = tmp.path().join("nvidia_icd.json");
        let fake_nv_egl = tmp.path().join("10_nvidia.json");
        let fake_mesa_egl = tmp.path().join("50_mesa.json");
        let icds = IcdPaths {
            nvidia_egl: fake_nv_egl.clone(),
            mesa_egl: fake_mesa_egl.clone(),
            nvidia_vk: fake_nv.clone(),
            radeon_vk: fake_radeon.clone(),
            radeon_vk_alt: tmp.path().join("radeon_icd.x86_64.json"),
            intel_vk: fake_intel.clone(),
            intel_vk_alt: tmp.path().join("intel_icd.x86_64.json"),
        };

        let amd = make_gpu(GpuVendor::Amd, 0x1002, 0x13c0, false, "/dev/dri/renderD128");
        let env_amd_missing_egl = vendor_env_vars_with_icds(&amd, &icds);
        assert!(!env_amd_missing_egl.iter().any(|(k, _)| *k == "__EGL_VENDOR_LIBRARY_FILENAMES"));
        fs::write(&fake_mesa_egl, "{}").expect("write fake mesa egl");
        let env_amd = vendor_env_vars_with_icds(&amd, &icds);
        assert!(env_amd.contains(&("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR_JSON)));
        assert!(env_amd.contains(&("vblank_mode", "0")));
        assert!(env_amd.contains(&("mesa_glthread", "true")));
        assert!(!env_amd.iter().any(|(_, v)| v.contains("nvidia")));
        assert!(!env_amd.iter().any(|(k, _)| *k == "VK_ICD_FILENAMES" || *k == "VK_DRIVER_FILES"));

        let env_amd_vsync = vendor_env_vars_with_icds_mode(&amd, &icds, true);
        assert!(env_amd_vsync.contains(&("vblank_mode", "3")));

        fs::write(&fake_radeon, "{}").expect("write fake radeon icd");
        let env_amd_radv = vendor_env_vars_with_icds(&amd, &icds);
        assert!(env_amd_radv.contains(&("VK_ICD_FILENAMES", RADEON_VK_ICD_JSON)));
        assert!(env_amd_radv.contains(&("VK_DRIVER_FILES", RADEON_VK_ICD_JSON)));

        let intel = make_gpu(GpuVendor::Intel, 0x8086, 0x9a49, false, "/dev/dri/renderD128");
        let env_intel = vendor_env_vars_with_icds(&intel, &icds);
        assert_eq!(
            env_intel,
            vec![
                ("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL_VENDOR_JSON),
                ("vblank_mode", "0"),
                ("mesa_glthread", "true"),
                ("MESA_SHADER_CACHE_DISABLE", "false"),
                ("MESA_SHADER_CACHE_MAX_SIZE", "2G"),
                ("VK_LOADER_LAYERS_DISABLE", "all"),
            ]
        );
        fs::write(&fake_intel, "{}").expect("write fake intel icd");
        let env_intel_vk = vendor_env_vars_with_icds(&intel, &icds);
        assert!(env_intel_vk.contains(&("VK_ICD_FILENAMES", INTEL_VK_ICD_JSON)));
        assert!(env_intel_vk.contains(&("VK_DRIVER_FILES", INTEL_VK_ICD_JSON)));

        let nv = make_gpu(GpuVendor::Nvidia, 0x10de, 0x2d05, true, "/dev/dri/renderD129");
        let env_nv_no_vk = vendor_env_vars_with_icds(&nv, &icds);
        assert!(!env_nv_no_vk.iter().any(|(k, _)| *k == "__EGL_VENDOR_LIBRARY_FILENAMES"));
        assert!(!env_nv_no_vk.iter().any(|(k, _)| *k == "VK_ICD_FILENAMES" || *k == "VK_DRIVER_FILES"));

        fs::write(&fake_nv_egl, "{}").expect("write fake nvidia egl");
        fs::write(&fake_nv, "{}").expect("write fake nvidia icd");
        let env_nv = vendor_env_vars_with_icds(&nv, &icds);
        assert!(env_nv.contains(&("__NV_PRIME_RENDER_OFFLOAD", "1")));
        assert!(env_nv.contains(&("__GLX_VENDOR_LIBRARY_NAME", "nvidia")));
        assert!(env_nv.contains(&("__EGL_VENDOR_LIBRARY_FILENAMES", NVIDIA_EGL_VENDOR_JSON)));
        assert!(env_nv.contains(&("VK_ICD_FILENAMES", NVIDIA_VK_ICD_JSON)));
        assert!(env_nv.contains(&("VK_DRIVER_FILES", NVIDIA_VK_ICD_JSON)));
        assert!(env_nv.contains(&("__GL_SYNC_TO_VBLANK", "0")));
        assert!(env_nv.contains(&("__GL_THREADED_OPTIMIZATIONS", "1")));
        assert!(env_nv.contains(&("__GL_SHADER_DISK_CACHE", "1")));
        assert!(env_nv.contains(&("__GL_SHADER_DISK_CACHE_SKIP_CLEANUP", "1")));
        assert!(env_nv.contains(&("__GL_SHADER_DISK_CACHE_SIZE", "2147483648")));
        assert!(env_nv.contains(&("VK_LOADER_LAYERS_DISABLE", "all")));
        assert!(env_amd.contains(&("VK_LOADER_LAYERS_DISABLE", "all")));
        let env_nv_vsync = vendor_env_vars_with_icds_mode(&nv, &icds, true);
        assert!(env_nv_vsync.contains(&("__GL_SYNC_TO_VBLANK", "1")));
    }

    #[test]
    fn select_gpu_ranks_discrete_above_integrated() {
        let amd_igpu = make_gpu(GpuVendor::Amd, 0x1002, 0x13c0, false, "/dev/dri/renderD128");
        let nv_dgpu = make_gpu(GpuVendor::Nvidia, 0x10de, 0x2d05, true, "/dev/dri/renderD129");
        let amd_dgpu = make_gpu(GpuVendor::Amd, 0x1002, 0x744c, true, "/dev/dri/renderD130");

        let list = vec![amd_igpu.clone(), nv_dgpu.clone(), amd_dgpu.clone()];
        assert_eq!(select_gpu(&list, true).map(|g| g.device_id), Some(0x2d05));
        assert_eq!(select_gpu(&list, false).map(|g| g.device_id), Some(0x13c0));

        let amd_only = vec![amd_igpu, amd_dgpu];
        assert_eq!(select_gpu(&amd_only, true).map(|g| g.device_id), Some(0x744c));
        assert_eq!(select_gpu(&amd_only, false).map(|g| g.device_id), Some(0x13c0));
    }

    #[test]
    fn amd_cross_gpu_linear_dmabuf_detects_nvidia_connected_display() {
        let tmp = tempdir().expect("tempdir");
        fs::create_dir_all(tmp.path().join("card1/device")).expect("card1");
        fs::create_dir_all(tmp.path().join("card2/device")).expect("card2");
        fs::create_dir_all(tmp.path().join("card1-HDMI-A-1")).expect("conn1");
        fs::create_dir_all(tmp.path().join("card2-DP-3")).expect("conn2");
        fs::write(tmp.path().join("card1/device/vendor"), "0x1002\n").expect("v1");
        fs::write(tmp.path().join("card2/device/vendor"), "0x10de\n").expect("v2");
        fs::write(tmp.path().join("card1-HDMI-A-1/status"), "disconnected\n").expect("s1");
        fs::write(tmp.path().join("card2-DP-3/status"), "connected\n").expect("s2");

        let amd = make_gpu(GpuVendor::Amd, 0x1002, 0x13c0, false, "/dev/dri/renderD128");
        let nv = make_gpu(GpuVendor::Nvidia, 0x10de, 0x2d05, true, "/dev/dri/renderD129");
        assert!(needs_amd_cross_gpu_linear_dmabuf_in(&amd, tmp.path()));
        assert!(!needs_amd_cross_gpu_linear_dmabuf_in(&nv, tmp.path()));

        fs::write(tmp.path().join("card1-HDMI-A-1/status"), "connected\n").expect("s1 on");
        assert!(!needs_amd_cross_gpu_linear_dmabuf_in(&amd, tmp.path()));
    }

    #[test]
    fn scan_drm_render_nodes_reads_sysfs_fixture() {
        let tmp = tempdir().expect("tempdir");
        let r128 = tmp.path().join("renderD128/device");
        let r129 = tmp.path().join("renderD129/device");
        fs::create_dir_all(&r128).expect("mkdir r128");
        fs::create_dir_all(&r129).expect("mkdir r129");
        fs::write(r128.join("vendor"), "0x1002\n").expect("vendor");
        fs::write(r128.join("device"), "0x13c0\n").expect("device");
        fs::write(r128.join("uevent"), "DRIVER=amdgpu\n").expect("uevent");
        fs::write(r128.join("mem_info_vram_total"), "536870912\n").expect("vram");

        fs::write(r129.join("vendor"), "0x10de\n").expect("vendor");
        fs::write(r129.join("device"), "0x2d05\n").expect("device");
        fs::write(r129.join("uevent"), "DRIVER=nvidia\n").expect("uevent");

        let icds = IcdPaths {
            nvidia_egl: tmp.path().join("none"),
            mesa_egl: tmp.path().join("none"),
            nvidia_vk: tmp.path().join("none"),
            radeon_vk: tmp.path().join("none"),
            radeon_vk_alt: tmp.path().join("none"),
            intel_vk: tmp.path().join("none"),
            intel_vk_alt: tmp.path().join("none"),
        };
        let found = scan_drm_render_nodes_in(tmp.path(), &icds);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].vendor, GpuVendor::Nvidia);
        assert!(found[0].is_discrete);
        assert_eq!(found[1].vendor, GpuVendor::Amd);
        assert!(!found[1].is_discrete);
    }

    #[test]
    fn parse_qemu_version_handles_standard_banner() {
        let ver = parse_qemu_version(
            Path::new("/usr/bin/qemu-system-x86_64"),
            "QEMU emulator version 11.1.4\nCopyright (c) 2003-2026\n",
        )
        .expect("parse version");
        assert_eq!((ver.major, ver.minor, ver.patch), (11, 1, 4));
    }

    #[test]
    fn cpuinfo_virtualization_matches_exact_flags() {
        assert!(cpuinfo_has_virtualization("flags\t\t: fpu vme svm sse4_2\n"));
        assert!(cpuinfo_has_virtualization("flags\t\t: fpu vmx avx2\n"));
        assert!(!cpuinfo_has_virtualization("flags\t\t: fpu sse4_2 vmxnet\n"));
    }
}
