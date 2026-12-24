//! Host-guest integration: port allocation, ADB bridge with isolation mode, package installer,
//! app catalog and `.desktop` shortcuts, shared media transfer, clipboard/text input, screenshot
//! and screen recording, virtual hardware controls, audio routing, and diagnostic log export.

pub mod adb;
pub mod apk_meta;
pub mod apps;
pub mod capture;
pub mod clipboard;
pub mod hardware;
pub mod installer;
pub mod media;
pub mod ports;

use std::path::PathBuf;

use qp_core::models::InstallErrorKind;
use thiserror::Error;

pub type GuestResult<T> = Result<T, GuestError>;

#[derive(Debug, Error)]
pub enum GuestError {
    #[error("no free {protocol} port found starting at {base_port} within {range} attempts")]
    PortExhausted {
        protocol: &'static str,
        base_port: u16,
        range: u16,
    },
    #[error("invalid port {port}; must be >= {min}")]
    InvalidPort { port: u16, min: u16 },
    #[error("adb executable was not found on PATH")]
    AdbUnavailable,
    #[error("adb is disabled for this instance")]
    AdbDisabled,
    #[error("adb command '{operation}' failed (exit {code:?}): {detail}")]
    AdbCommandFailed {
        operation: &'static str,
        code: Option<i32>,
        detail: String,
    },
    #[error("adb command '{operation}' timed out after {timeout_ms} ms")]
    AdbTimeout {
        operation: &'static str,
        timeout_ms: u64,
    },
    #[error("guest operating system is not ready yet")]
    GuestNotReady,
    #[error("package installation failed ({kind:?}): {detail}")]
    Install {
        kind: InstallErrorKind,
        detail: String,
    },
    #[error("another package installation is already running")]
    InstallBusy,
    #[error("package installation was cancelled")]
    InstallCancelled,
    #[error("system package '{package_id}' cannot be uninstalled")]
    SystemAppProtected { package_id: String },
    #[error("invalid Android package identifier '{package_id}'")]
    InvalidPackageId { package_id: String },
    #[error("archive entry '{entry}' attempts path traversal")]
    PathTraversal { entry: String },
    #[error("invalid path {path}: {reason}")]
    InvalidPath { path: PathBuf, reason: String },
    #[error("insufficient disk space: need {required_bytes} bytes, {available_bytes} bytes available")]
    InsufficientSpace {
        required_bytes: u64,
        available_bytes: u64,
    },
    #[error("clipboard payload too large: {size_bytes} bytes exceeds limit {max_bytes} bytes")]
    ClipboardTooLarge { size_bytes: usize, max_bytes: usize },
    #[error("invalid text input: {reason}")]
    InvalidTextInput { reason: String },
    #[error("guest clipboard command is unsupported on this Android image: {detail}")]
    ClipboardUnsupported { detail: String },
    #[error("ffmpeg executable was not found on PATH")]
    FfmpegUnavailable,
    #[error("screen recorder is already running")]
    RecorderAlreadyRunning,
    #[error("screen recorder failed: {detail}")]
    RecorderFailed { detail: String },
    #[error("image encoding failed: {detail}")]
    ImageEncodeFailed { detail: String },
    #[error("invalid GPS coordinates: {reason}")]
    InvalidLocation { reason: String },
    #[error("audio controller (wpctl or pactl) was not found on PATH")]
    AudioControlUnavailable,
    #[error("audio control command failed: {detail}")]
    AudioControlFailed { detail: String },
    #[error("I/O error at {path:?}: {source}")]
    Io {
        path: Option<PathBuf>,
        #[source]
        source: std::io::Error,
    },
    #[error("archive error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("core error: {0}")]
    Core(#[from] qp_core::CoreError),
    #[error("config error: {0}")]
    Config(#[from] qp_core::config::ConfigError),
}

impl GuestError {
    /// Returns a localized message key from `qp_core::i18n` suitable for display to gamers
    /// without exposing raw CLI/ADB diagnostics.
    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::PortExhausted { .. } | Self::InvalidPort { .. } => "install.err_runtime_unreachable",
            Self::AdbUnavailable
            | Self::AdbDisabled
            | Self::AdbCommandFailed { .. }
            | Self::AdbTimeout { .. } => "install.err_runtime_unreachable",
            Self::GuestNotReady => "install.err_guest_not_ready",
            Self::Install { kind, .. } => install_error_i18n_key(*kind),
            Self::InstallBusy => "install.err_busy",
            Self::InstallCancelled => "install.err_transfer_failed",
            Self::SystemAppProtected { .. } => "home.uninstall_system_denied",
            Self::InvalidPackageId { .. } => "install.err_invalid_archive",
            Self::PathTraversal { .. } => "install.err_invalid_bundle",
            Self::InvalidPath { .. } => "error.invalid_file",
            Self::InsufficientSpace { .. } => "error.disk_full",
            Self::ClipboardTooLarge { .. } | Self::InvalidTextInput { .. } => "error.invalid_file",
            Self::ClipboardUnsupported { .. } => "clipboard.unsupported",
            Self::FfmpegUnavailable | Self::RecorderAlreadyRunning | Self::RecorderFailed { .. } => {
                "media.record_failed"
            }
            Self::ImageEncodeFailed { .. } => "error.invalid_file",
            Self::InvalidLocation { .. } => "gps.invalid_coords",
            Self::AudioControlUnavailable | Self::AudioControlFailed { .. } => {
                "install.err_runtime_unreachable"
            }
            Self::Io { source, .. } => match source.kind() {
                std::io::ErrorKind::PermissionDenied => "error.permission_denied",
                std::io::ErrorKind::StorageFull => "error.disk_full",
                _ => "error.invalid_file",
            },
            Self::Zip(_) => "install.err_invalid_archive",
            Self::Json(_) => "install.err_invalid_bundle",
            Self::Core(_) | Self::Config(_) => "error.invalid_file",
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

/// Maps an [`InstallErrorKind`] to its localized `qp_core::i18n` message key.
pub fn install_error_i18n_key(kind: InstallErrorKind) -> &'static str {
    match kind {
        InstallErrorKind::AlreadyInProgress => "install.err_busy",
        InstallErrorKind::RuntimeUnreachable => "install.err_runtime_unreachable",
        InstallErrorKind::RuntimeStopped => "install.err_runtime_stopped",
        InstallErrorKind::GuestNotReady => "install.err_guest_not_ready",
        InstallErrorKind::HostDiskFull => "install.err_host_disk_full",
        InstallErrorKind::TransferFailed => "install.err_transfer_failed",
        InstallErrorKind::AlreadyExists => "install.err_already_exists",
        InstallErrorKind::SignatureMismatch => "install.err_signature_mismatch",
        InstallErrorKind::VersionDowngrade => "install.err_version_downgrade",
        InstallErrorKind::InsufficientGuestStorage => "install.err_guest_storage",
        InstallErrorKind::Arm32Unsupported => "install.err_arm32_a17",
        InstallErrorKind::AbiIncompatible => "install.err_abi_incompatible",
        InstallErrorKind::SdkIncompatible => "install.err_sdk_incompatible",
        InstallErrorKind::MissingFeature => "install.err_missing_feature",
        InstallErrorKind::InvalidArchive => "install.err_invalid_archive",
        InstallErrorKind::InvalidBundle => "install.err_invalid_bundle",
        InstallErrorKind::ObbFailed => "install.err_obb_failed",
        InstallErrorKind::Other(_) => "install.err_generic",
    }
}

/// Validates an Android package identifier (dot-separated ASCII identifier segments).
pub fn validate_package_id(package_id: &str) -> GuestResult<()> {
    if package_id.is_empty() || package_id.len() > 255 {
        return Err(GuestError::InvalidPackageId {
            package_id: package_id.to_string(),
        });
    }
    let valid = package_id.split('.').all(|segment| {
        let mut chars = segment.chars();
        match chars.next() {
            Some(first) if first.is_ascii_alphabetic() || first == '_' => {
                chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
            _ => false,
        }
    });
    if !valid {
        return Err(GuestError::InvalidPackageId {
            package_id: package_id.to_string(),
        });
    }
    Ok(())
}

/// Single-quotes an argument for Android's remote `/system/bin/sh` used by `adb shell`.
pub(crate) fn shell_quote(arg: &str) -> String {
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('\'');
    for ch in arg.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

pub use adb::AdbClient;
pub use apps::{
    cache_app_icon_from_guest, clear_app_data, default_applications_dir,
    extract_apk_icon_from_zip, format_desktop_entry, launch_app, list_installed_apps,
    remove_desktop_shortcut, stop_app, uninstall_app, write_desktop_shortcut,
    DesktopShortcutOptions,
};
pub use capture::{
    detect_ffmpeg, encode_png_rgba, save_screenshot_rgba, save_screenshot_rgba_named,
    ScreenRecorder, RecordingConfig, RecordingContainer, MIN_RECORDING_FREE_BYTES,
};
pub use clipboard::{
    encode_input_text_commands, read_guest_clipboard, send_copy_keyevent, send_paste_keyevent,
    sha256_hex, type_unicode_text, write_guest_clipboard, ClipboardOrigin, ClipboardSyncGuard,
    MAX_CLIPBOARD_BYTES,
};
pub use hardware::{
    build_host_summary, export_diagnostic_bundle, free_guest_memory, nav_back, nav_home,
    nav_recents, parse_mem_available_mb, query_display_density, query_display_size,
    redact_sensitive_text, reset_mock_location, set_mock_location, set_orientation,
    set_pointer_location, set_preferred_refresh_rate, set_show_taps,
    set_soft_keyboard_suppressed, shake_accelerometer_samples, swap_orientation, trigger_shake,
    validate_coordinates, AccelerometerSample, AudioBackend, AudioController, LocationStore,
    MemoryTrimReport, Orientation, VOLUME_STEP,
};
pub use installer::{
    extract_bundle, parse_install_error, validate_zip_archive, BundleFormat, ExtractedBundle,
    InstallResult, ObbEntry, PackageInstaller,
};
pub use media::{
    build_media_scan_command, delete_media_file, export_guest_file, import_host_file,
    list_shared_media, open_media_folder, ImportResult, MediaItem, MediaKind,
};
pub use ports::{
    probe_tcp_available, probe_udp_available, InstancePorts, PortAllocator, PortProtocol,
    DEFAULT_FORWARD_SCAN_RANGE, DEFAULT_SERVICE_SCAN_RANGE,
};

#[cfg(test)]
mod tests {
    use super::*;
    use qp_core::i18n::{tr, Locale};

    #[test]
    fn all_error_i18n_keys_exist_in_both_locales() {
        let kinds = [
            InstallErrorKind::AlreadyInProgress,
            InstallErrorKind::RuntimeUnreachable,
            InstallErrorKind::RuntimeStopped,
            InstallErrorKind::GuestNotReady,
            InstallErrorKind::HostDiskFull,
            InstallErrorKind::TransferFailed,
            InstallErrorKind::AlreadyExists,
            InstallErrorKind::SignatureMismatch,
            InstallErrorKind::VersionDowngrade,
            InstallErrorKind::InsufficientGuestStorage,
            InstallErrorKind::AbiIncompatible,
            InstallErrorKind::Arm32Unsupported,
            InstallErrorKind::SdkIncompatible,
            InstallErrorKind::MissingFeature,
            InstallErrorKind::InvalidArchive,
            InstallErrorKind::InvalidBundle,
            InstallErrorKind::ObbFailed,
            InstallErrorKind::Other(-99),
        ];
        for kind in kinds {
            let key = install_error_i18n_key(kind);
            assert!(!tr(Locale::EnUs, key).is_empty(), "missing en_us key {key}");
            assert!(!tr(Locale::RuRu, key).is_empty(), "missing ru_ru key {key}");
        }

        let errors = [
            GuestError::AdbUnavailable,
            GuestError::AdbDisabled,
            GuestError::GuestNotReady,
            GuestError::InstallBusy,
            GuestError::InstallCancelled,
            GuestError::SystemAppProtected {
                package_id: "com.android.settings".to_string(),
            },
            GuestError::PathTraversal {
                entry: "../evil".to_string(),
            },
            GuestError::InsufficientSpace {
                required_bytes: 10,
                available_bytes: 1,
            },
            GuestError::FfmpegUnavailable,
            GuestError::InvalidLocation {
                reason: "out of range".to_string(),
            },
        ];
        for err in errors {
            let key = err.i18n_key();
            assert!(!tr(Locale::EnUs, key).is_empty(), "missing en_us key {key}");
            assert!(!tr(Locale::RuRu, key).is_empty(), "missing ru_ru key {key}");
        }
    }
}
