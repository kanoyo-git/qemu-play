//! QEMU/KVM command generation, GPU detection, QMP control, P2P D-Bus Display1 DMABUF/MultiTouch,
//! zero-debug image provisioning, and instance lifecycle management.

pub mod command;
pub mod dbus_display;
pub mod gpu;
pub mod lifecycle;
pub mod provision;
pub mod qmp;

use std::path::PathBuf;

use thiserror::Error;

pub type QemuResult<T> = Result<T, QemuError>;

/// Errors produced by host probing, QEMU launching, QMP/D-Bus IPC, provisioning, and lifecycle control.
#[derive(Debug, Error)]
pub enum QemuError {
    #[error("KVM device /dev/kvm is not accessible: {reason}")]
    KvmUnavailable { reason: String },
    #[error("QEMU binary qemu-system-x86_64 was not found on PATH")]
    QemuNotFound,
    #[error("failed to probe QEMU version: {detail}")]
    QemuProbeFailed { detail: String },
    #[error("CPU hardware virtualization (VT-x / AMD-V) is disabled or unavailable")]
    CpuVirtUnavailable,
    #[error("no suitable GPU render node found for hardware rendering")]
    NoGpuAvailable,
    #[error("invalid VM launch configuration: {0}")]
    InvalidConfig(String),
    #[error("instance '{instance_id}' is already running")]
    InstanceAlreadyRunning { instance_id: String },
    #[error("QMP connection to {path} failed: {detail}")]
    QmpConnect { path: PathBuf, detail: String },
    #[error("QMP protocol error: {0}")]
    QmpProtocol(String),
    #[error("QMP command '{command}' failed ({class}): {desc}")]
    QmpCommand {
        command: String,
        class: String,
        desc: String,
    },
    #[error("QMP operation timed out after {timeout_ms} ms")]
    QmpTimeout { timeout_ms: u64 },
    #[error("P2P D-Bus display error: {0}")]
    Dbus(String),
    #[error("D-Bus display handshake timed out after {timeout_ms} ms")]
    DbusTimeout { timeout_ms: u64 },
    #[error("required host tool '{tool}' was not found on PATH")]
    MissingHostTool { tool: &'static str },
    #[error("external command '{program}' failed (exit {code:?}): {detail}")]
    ExternalCommand {
        program: String,
        code: Option<i32>,
        detail: String,
    },
    #[error("download failed for '{artifact}' from {url}: {detail}")]
    DownloadFailed {
        artifact: String,
        url: String,
        detail: String,
    },
    #[error("checksum mismatch for '{artifact}': expected {expected}, got {actual}")]
    ChecksumMismatch {
        artifact: String,
        expected: String,
        actual: String,
    },
    #[error("size mismatch for '{artifact}': expected {expected} bytes, got {actual} bytes")]
    SizeMismatch {
        artifact: String,
        expected: u64,
        actual: u64,
    },
    #[error("archive entry '{entry}' escapes target directory")]
    PathTraversal { entry: String },
    #[error("failed to patch guest initrd: {0}")]
    InitrdPatch(String),
    #[error("QEMU process failed to start: {0}")]
    SpawnFailed(String),
    #[error("QEMU process terminated unexpectedly (exit {code:?}, signal {signal:?})")]
    ProcessCrashed {
        code: Option<i32>,
        signal: Option<i32>,
    },
    #[error("operation timed out: {0}")]
    Timeout(String),
    #[error("I/O error at {path:?}: {source}")]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("GLib/GIO error: {0}")]
    Glib(#[from] glib::Error),
    #[error("Unix error: {0}")]
    Nix(#[from] nix::errno::Errno),
    #[error("guest integration error: {0}")]
    Guest(#[source] Box<qp_guest::GuestError>),
}

impl From<std::io::Error> for QemuError {
    fn from(err: std::io::Error) -> Self {
        Self::io(err)
    }
}

impl From<qp_guest::GuestError> for QemuError {
    fn from(err: qp_guest::GuestError) -> Self {
        Self::Guest(Box::new(err))
    }
}

impl QemuError {
    /// Maps errors to localized `qp_core::i18n` keys without leaking CLI/QMP jargon.
    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::Io { source, .. } => match source.kind() {
                std::io::ErrorKind::PermissionDenied => "error.permission_denied",
                std::io::ErrorKind::StorageFull => "error.disk_full",
                _ => "error.invalid_file",
            },
            Self::ChecksumMismatch { .. }
            | Self::SizeMismatch { .. }
            | Self::PathTraversal { .. }
            | Self::InitrdPatch(_) => "error.invalid_file",
            Self::KvmUnavailable { .. }
            | Self::QemuNotFound
            | Self::QemuProbeFailed { .. }
            | Self::CpuVirtUnavailable
            | Self::NoGpuAvailable
            | Self::InvalidConfig(_)
            | Self::InstanceAlreadyRunning { .. }
            | Self::QmpConnect { .. }
            | Self::QmpProtocol(_)
            | Self::QmpCommand { .. }
            | Self::QmpTimeout { .. }
            | Self::Dbus(_)
            | Self::DbusTimeout { .. }
            | Self::MissingHostTool { .. }
            | Self::ExternalCommand { .. }
            | Self::DownloadFailed { .. }
            | Self::SpawnFailed(_)
            | Self::ProcessCrashed { .. }
            | Self::Timeout(_)
            | Self::Json(_)
            | Self::Glib(_)
            | Self::Nix(_) => "boot.starting",
            Self::Guest(err) => err.i18n_key(),
        }
    }

    pub(crate) fn io_path(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    pub(crate) fn io(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }
}

pub use command::{build_qemu_command, AudioDeviceKind, QemuCommandSpec, VmLaunchSpec};
pub use dbus_display::{
    sanitize_dmabuf_frame, sanitize_dmabuf_frame_inline, sanitize_fourcc, DbusDisplayClient,
    DmabufFrame, DrainedFrames, FrameEvent, FrameMailbox, FrameMetrics, FrameStatsSnapshot,
    QemuInputSender, FOURCC_AB24, FOURCC_AR24, FOURCC_XB24, FOURCC_XR24, MAX_DMABUF_PLANES,
};
pub use gpu::{
    check_cpu_virtualization, check_kvm_accessible, check_qemu_available, probe_host_capabilities,
    scan_drm_render_nodes, select_gpu, vendor_env_vars, vendor_env_vars_for_mode,
    HostCapabilities, IcdPaths, QemuVersion,
};
pub use lifecycle::{
    apply_host_process_tuning, apply_host_thread_tuning, apply_host_thread_tuning_role,
    can_enable_cpu_pm, install_via_xfer, logical_cpu_count, physical_core_count,
    reset_host_process_affinity, reset_host_thread_affinity, AdbBootProbe, GuestCommandSender,
    HostThreadRole, InstanceRunner, LifecycleEvent,
};
pub use provision::{
    a13_runtime_ready, a17_runtime_ready, backup_userdata_tar_zst, build_gki61_initrd,
    clone_instance_disk, compact_sparse_disk, ensure_a13_runtime, ensure_a17_runtime,
    extract_bliss_from_iso, provision_bliss20_gki612, PrebuiltCompression, PrebuiltFile,
    PrebuiltManifest, PrebuiltRole, BLISS20_ISO, DEFAULT_PREBUILT_BASE_URL, EMU_API37_SYSIMG,
    GKI612_BZIMAGE, GKI612_INITRAMFS, INITRD_A17_SCHEMA_VERSION, MTG_A17_ZIP,
    PREBUILT_MANIFEST_SCHEMA_VERSION, REQUIRED_GKI612_MODULES, TETO_A17_BUNDLE,
    create_sparse_userdata, ensure_artifact, ensure_initrd_current, ensure_teto_overlay,
    ensure_userdata_project_quota, extract_bliss16_from_iso, initrd_needs_rebuild,
    patch_bliss16_init_script, provision_bliss16_gki61, resolve_a17_kernel_bzimage,
    resolve_custom_qemu_lib_dir, resolve_kernel_bzimage, resolve_qemu_binary,
    resolve_qemu_firmware_dir, restore_userdata_tar_zst, sha256_file,
    verify_sha256, ArtifactSpec, InitrdPatchConfig, ProvisionProgress, ProvisionStage,
    ProvisionedAssets, BLISS16_ISO, DEFAULT_DEVICE_PROPS, GKI61_BZIMAGE, GKI61_INITRAMFS,
    HARDENED_DEVICE_PROPS, INITRD_SCHEMA_MARKER_REL, INITRD_SCHEMA_VERSION,
    QEMUPLAY_A17_KERNEL_FILENAME, QEMUPLAY_KERNEL_FILENAME, QEMUPLAY_LIB_REL, QEMUPLAY_QEMU_REL,
    REQUIRED_GKI61_MODULES,
    TANGORPRO_FINGERPRINT, TETO_A13_BUNDLE, TETO_OVERLAY_FILENAME,
};
pub use qmp::{QmpClient, QmpMouseInfo, VmStatus};
