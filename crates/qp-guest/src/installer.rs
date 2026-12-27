//! Single-job serialized package installer supporting `.apk`, `.xapk`, `.apkm`, `.apks`,
//! loose split APKs, and `.obb` expansion placement with strict archive safety checks.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossbeam_channel::Sender;
use qp_core::models::{InstallErrorKind, InstallProgress, InstallStage};
use serde::Deserialize;
use tempfile::TempDir;
use zip::ZipArchive;

use crate::adb::AdbClient;
use crate::{shell_quote, validate_package_id, GuestError, GuestResult};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(300);
const OBB_PUSH_TIMEOUT: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
pub const ANDROID17_ABIS: &[&str] = &["x86_64", "arm64-v8a", "x86"];
pub const ANDROID13_ABIS: &[&str] = &["x86_64", "arm64-v8a", "x86", "armeabi-v7a"];
const KNOWN_ABIS: [&str; 5] = ["arm64-v8a", "armeabi-v7a", "x86_64", "x86", "armeabi"];
const UNIX_FILE_TYPE_MASK: u32 = 0o170000;
const UNIX_SYMLINK: u32 = 0o120000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleFormat {
    Apk,
    Xapk,
    Apkm,
    Apks,
}

impl BundleFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        match ext.as_str() {
            "apk" => Some(Self::Apk),
            "xapk" => Some(Self::Xapk),
            "apkm" => Some(Self::Apkm),
            "apks" => Some(Self::Apks),
            _ => None,
        }
    }

    pub fn is_bundle(self) -> bool {
        !matches!(self, Self::Apk)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObbEntry {
    pub local_path: PathBuf,
    pub package_name: String,
    pub filename: String,
    pub guest_path: String,
}

pub struct ExtractedBundle {
    pub temp_dir: TempDir,
    pub package_name: Option<String>,
    pub display_name: Option<String>,
    pub version_name: Option<String>,
    pub version_code: Option<u64>,
    pub apk_files: Vec<PathBuf>,
    pub obb_files: Vec<ObbEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallResult {
    pub package_name: Option<String>,
    pub display_name: Option<String>,
    pub icon_png: Option<Vec<u8>>,
    pub installed_apks: usize,
    pub installed_obbs: usize,
    pub verified_installed: bool,
}

#[derive(Debug, Deserialize)]
struct XapkManifest {
    package_name: Option<String>,
    name: Option<String>,
    version_name: Option<String>,
    #[serde(default)]
    version_code: Option<serde_json::Value>,
    #[serde(default)]
    split_apks: Vec<XapkSplitApk>,
    #[serde(default)]
    expansions: Vec<XapkExpansion>,
}

#[derive(Debug, Deserialize)]
struct XapkSplitApk {
    file: String,
    #[serde(default)]
    id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct XapkExpansion {
    file: String,
    #[serde(default)]
    install_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApkmInfo {
    pname: Option<String>,
    app_name: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    versioncode: Option<serde_json::Value>,
}

struct BusyGuard {
    flag: Arc<AtomicBool>,
}

impl BusyGuard {
    fn try_acquire(flag: &Arc<AtomicBool>) -> GuestResult<Self> {
        if flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(GuestError::InstallBusy);
        }
        Ok(Self {
            flag: Arc::clone(flag),
        })
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
    }
}

/// Check the combined APK set before split selection: a base APK can have
/// no native libraries while all its libraries live in ABI-specific splits.
fn check_arm32<'a>(
    apks: impl IntoIterator<Item = &'a Path>,
    target_abis: &[&str],
) -> GuestResult<()> {
    if target_abis != ANDROID17_ABIS {
        return Ok(());
    }
    let mut arm32 = false;
    for apk in apks {
        let zip = ZipArchive::new(File::open(apk).map_err(|e| GuestError::io_path(apk, e))?)?;
        for name in zip.file_names() {
            let Some(("lib", path)) = name.split_once('/') else {
                continue;
            };
            let Some((abi, lib)) = path.split_once('/') else {
                continue;
            };
            if !lib.ends_with(".so") {
                continue;
            }
            if target_abis.contains(&abi) {
                return Ok(());
            }
            arm32 |= matches!(abi, "armeabi" | "armeabi-v7a");
        }
    }
    if arm32 {
        return Err(GuestError::Install {
            kind: InstallErrorKind::Arm32Unsupported,
            detail: "Android 17 requires ARM64 or x86 libraries".into(),
        });
    }
    Ok(())
}

/// Serialized package installer enforcing a single concurrent package mutation per instance.
#[derive(Clone, Default)]
pub struct PackageInstaller {
    busy: Arc<AtomicBool>,
}

impl PackageInstaller {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_busy(&self) -> bool {
        self.busy.load(Ordering::Acquire)
    }

    /// Installs a single `.apk`, `.xapk`, `.apkm`, or `.apks` file into the guest.
    pub fn install_package(
        &self,
        adb: &AdbClient,
        package_path: &Path,
        target_abis: &[&str],
        cancel: Option<&AtomicBool>,
        progress_tx: Option<&Sender<InstallProgress>>,
    ) -> GuestResult<InstallResult> {
        self.install_if_ready(Some(adb), package_path, target_abis, cancel, progress_tx)
    }

    /// Check package compatibility even when developer ADB is disabled.
    pub fn install_if_ready(
        &self,
        adb: Option<&AdbClient>,
        package_path: &Path,
        target_abis: &[&str],
        cancel: Option<&AtomicBool>,
        progress_tx: Option<&Sender<InstallProgress>>,
    ) -> GuestResult<InstallResult> {
        self.install_with_fallback(
            adb,
            package_path,
            target_abis,
            cancel,
            progress_tx,
            |_, _, _| Err("guest_not_ready".to_string()),
        )
    }

    /// Validates, extracts (if `.xapk`/`.apkm`/`.apks`), and installs a package using ADB when
    /// available or `fallback_install` (e.g. virtio-serial `xfer.sock`) when ADB is disabled.
    pub fn install_with_fallback<F>(
        &self,
        adb: Option<&AdbClient>,
        package_path: &Path,
        target_abis: &[&str],
        cancel: Option<&AtomicBool>,
        progress_tx: Option<&Sender<InstallProgress>>,
        fallback_install: F,
    ) -> GuestResult<InstallResult>
    where
        F: FnOnce(&[PathBuf], &[ObbEntry], &mut dyn FnMut(f32)) -> Result<(), String>,
    {
        let _guard = BusyGuard::try_acquire(&self.busy)?;
        check_cancelled(cancel)?;

        let format = BundleFormat::from_path(package_path).ok_or_else(|| GuestError::Install {
            kind: InstallErrorKind::InvalidArchive,
            detail: format!("unsupported package extension: {}", package_path.display()),
        })?;
        let display_label = package_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("package")
            .to_string();

        emit_progress(progress_tx, &display_label, InstallStage::Preparing, 0.05);
        ensure_regular_file(package_path)?;

        let uncompressed_bytes = validate_zip_archive(package_path)?;
        if !format.is_bundle() {
            check_arm32([package_path], target_abis)?;
        }
        if format.is_bundle() {
            let temp_root = std::env::temp_dir();
            check_free_space(&temp_root, uncompressed_bytes)?;
        }

        check_cancelled(cancel)?;
        let bundle = if format.is_bundle() {
            emit_progress(
                progress_tx,
                &display_label,
                InstallStage::ExtractingBundle,
                0.15,
            );
            Some(extract_bundle(package_path, target_abis)?)
        } else {
            None
        };
        check_cancelled(cancel)?;

        let apk_paths: Vec<PathBuf> = match &bundle {
            Some(b) => b.apk_files.clone(),
            None => vec![package_path.to_path_buf()],
        };
        let obb_entries: Vec<ObbEntry> = match &bundle {
            Some(b) => b.obb_files.clone(),
            None => Vec::new(),
        };
        let meta_apk = apk_paths.first().map(PathBuf::as_path);
        let package_name = bundle
            .as_ref()
            .and_then(|b| b.package_name.clone())
            .or_else(|| meta_apk.and_then(crate::apk_meta::extract_apk_package_name_from_zip));
        let display_name = bundle
            .as_ref()
            .and_then(|b| b.display_name.clone())
            .or_else(|| meta_apk.and_then(|p| crate::apk_meta::extract_apk_label_from_zip(p, None)))
            .or_else(|| Some(display_label.clone()));
        let icon_png = apk_paths
            .iter()
            .find_map(|p| crate::apps::extract_apk_icon_from_zip(p).ok().flatten());
        let pkg_label = display_name
            .as_deref()
            .or(package_name.as_deref())
            .unwrap_or(&display_label)
            .to_string();

        emit_progress(
            progress_tx,
            &pkg_label,
            InstallStage::WaitingForInstance,
            0.25,
        );

        let ready_adb = adb.filter(|client| client.is_ready());
        let Some(adb) = ready_adb else {
            emit_progress(progress_tx, &pkg_label, InstallStage::InstallingApks, 0.30);
            let mut progress_cb = |frac: f32| {
                let stage = if frac < 0.72 {
                    InstallStage::InstallingApks
                } else {
                    InstallStage::Finalizing
                };
                emit_progress(progress_tx, &pkg_label, stage, 0.30 + frac.clamp(0.0, 1.0) * 0.65);
            };
            fallback_install(&apk_paths, &obb_entries, &mut progress_cb).map_err(|detail| {
                if detail == "guest_not_ready" || detail.starts_with("xfer socket unavailable") {
                    GuestError::GuestNotReady
                } else {
                    GuestError::Install {
                        kind: parse_install_error(&detail),
                        detail,
                    }
                }
            })?;
            emit_progress(progress_tx, &pkg_label, InstallStage::Finalizing, 0.98);
            return Ok(InstallResult {
                package_name,
                display_name,
                icon_png,
                installed_apks: apk_paths.len(),
                installed_obbs: obb_entries.len(),
                verified_installed: true,
            });
        };

        check_cancelled(cancel)?;
        emit_progress(progress_tx, &pkg_label, InstallStage::InstallingApks, 0.50);
        if apk_paths.len() == 1 {
            adb.install_apk(&apk_paths[0], INSTALL_TIMEOUT)?;
        } else {
            adb.install_multiple(&apk_paths, INSTALL_TIMEOUT)?;
        }

        let mut pushed_obbs = 0usize;
        if !obb_entries.is_empty() {
            emit_progress(progress_tx, &pkg_label, InstallStage::CopyingObb, 0.72);
            for (idx, obb) in obb_entries.iter().enumerate() {
                check_cancelled(cancel)?;
                push_and_verify_obb(adb, obb)?;
                pushed_obbs += 1;
                let frac = 0.72 + 0.20 * ((idx + 1) as f32 / obb_entries.len() as f32);
                emit_progress(progress_tx, &pkg_label, InstallStage::CopyingObb, frac);
            }
        }

        emit_progress(progress_tx, &pkg_label, InstallStage::Finalizing, 0.95);
        let verified_installed = match &package_name {
            Some(pkg) => verify_package_installed(adb, pkg),
            None => true,
        };

        Ok(InstallResult {
            package_name,
            display_name,
            icon_png,
            installed_apks: apk_paths.len(),
            installed_obbs: pushed_obbs,
            verified_installed,
        })
    }

    /// Installs a set of loose split `.apk` files atomically via `adb install-multiple`.
    pub fn install_split_apks(
        &self,
        adb: &AdbClient,
        apk_paths: &[PathBuf],
        cancel: Option<&AtomicBool>,
        progress_tx: Option<&Sender<InstallProgress>>,
    ) -> GuestResult<InstallResult> {
        let _guard = BusyGuard::try_acquire(&self.busy)?;
        check_cancelled(cancel)?;
        if apk_paths.is_empty() {
            return Err(GuestError::Install {
                kind: InstallErrorKind::InvalidBundle,
                detail: "no APK files selected".to_string(),
            });
        }
        let label = apk_paths[0]
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("split-app")
            .to_string();

        emit_progress(progress_tx, &label, InstallStage::Preparing, 0.1);
        for path in apk_paths {
            ensure_regular_file(path)?;
            validate_zip_archive(path)?;
        }

        emit_progress(progress_tx, &label, InstallStage::WaitingForInstance, 0.25);
        if !adb.is_ready() {
            return Err(GuestError::GuestNotReady);
        }

        check_cancelled(cancel)?;
        emit_progress(progress_tx, &label, InstallStage::InstallingApks, 0.55);
        if apk_paths.len() == 1 {
            adb.install_apk(&apk_paths[0], INSTALL_TIMEOUT)?;
        } else {
            adb.install_multiple(apk_paths, INSTALL_TIMEOUT)?;
        }
        emit_progress(progress_tx, &label, InstallStage::Finalizing, 0.95);

        Ok(InstallResult {
            package_name: None,
            display_name: Some(label),
            icon_png: None,
            installed_apks: apk_paths.len(),
            installed_obbs: 0,
            verified_installed: true,
        })
    }
}

/// Validates a ZIP/APK/bundle archive by rejecting traversal entries and symlinks and streaming
/// every member to verify CRC32 integrity. Returns total uncompressed size in bytes.
pub fn validate_zip_archive(path: &Path) -> GuestResult<u64> {
    let file = File::open(path).map_err(|source| GuestError::io_path(path, source))?;
    let mut archive = ZipArchive::new(file).map_err(|err| GuestError::Install {
        kind: InstallErrorKind::InvalidArchive,
        detail: err.to_string(),
    })?;

    let mut total_uncompressed = 0u64;
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| GuestError::Install {
            kind: InstallErrorKind::InvalidArchive,
            detail: err.to_string(),
        })?;
        let name = entry.name().to_string();
        if let Some(mode) = entry.unix_mode() {
            if (mode & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK {
                return Err(GuestError::PathTraversal { entry: name });
            }
        }
        validate_relative_zip_path(&name)?;

        let mut sink = io::sink();
        let bytes = io::copy(&mut entry, &mut sink).map_err(|err| GuestError::Install {
            kind: InstallErrorKind::InvalidArchive,
            detail: format!("CRC/read error in '{name}': {err}"),
        })?;
        total_uncompressed = total_uncompressed.saturating_add(bytes);
    }

    Ok(total_uncompressed)
}

/// Extracts an `.xapk`, `.apkm`, or `.apks` bundle into an auto-cleaned temporary directory,
/// validating all paths against traversal and selecting compatible ABI splits.
pub fn extract_bundle(bundle_path: &Path, target_abis: &[&str]) -> GuestResult<ExtractedBundle> {
    let format = BundleFormat::from_path(bundle_path).ok_or_else(|| GuestError::Install {
        kind: InstallErrorKind::InvalidBundle,
        detail: format!("unsupported bundle extension: {}", bundle_path.display()),
    })?;
    let temp_dir = tempfile::Builder::new()
        .prefix("qemuplay-bundle-")
        .tempdir()
        .map_err(GuestError::io)?;

    let file = File::open(bundle_path).map_err(|source| GuestError::io_path(bundle_path, source))?;
    let mut archive = ZipArchive::new(file).map_err(|err| GuestError::Install {
        kind: InstallErrorKind::InvalidBundle,
        detail: err.to_string(),
    })?;

    let mut extracted_files = Vec::new();
    for idx in 0..archive.len() {
        let mut entry = archive.by_index(idx).map_err(|err| GuestError::Install {
            kind: InstallErrorKind::InvalidBundle,
            detail: err.to_string(),
        })?;
        let raw_name = entry.name().to_string();
        if let Some(mode) = entry.unix_mode() {
            if (mode & UNIX_FILE_TYPE_MASK) == UNIX_SYMLINK {
                return Err(GuestError::PathTraversal { entry: raw_name });
            }
        }
        let rel_path = validate_relative_zip_path(&raw_name)?;
        let out_path = temp_dir.path().join(&rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&out_path)
                .map_err(|source| GuestError::io_path(&out_path, source))?;
            continue;
        }
        if let Some(parent) = out_path.parent() {
            fs::create_dir_all(parent).map_err(|source| GuestError::io_path(parent, source))?;
        }
        let mut out_file =
            File::create(&out_path).map_err(|source| GuestError::io_path(&out_path, source))?;
        io::copy(&mut entry, &mut out_file).map_err(|source| GuestError::io_path(&out_path, source))?;
        extracted_files.push((rel_path, out_path));
    }

    let mut package_name = None;
    let mut display_name = None;
    let mut version_name = None;
    let mut version_code = None;
    let mut apk_candidates = Vec::new();
    let mut obb_files = Vec::new();
    let mut seen_obbs = HashSet::new();

    match format {
        BundleFormat::Xapk => {
            let manifest_path = temp_dir.path().join("manifest.json");
            if manifest_path.is_file() {
                let raw = fs::read_to_string(&manifest_path)
                    .map_err(|source| GuestError::io_path(&manifest_path, source))?;
                let manifest: XapkManifest = serde_json::from_str(&raw)?;
                if let Some(pkg) = manifest.package_name.as_deref() {
                    validate_package_id(pkg)?;
                    package_name = Some(pkg.to_string());
                }
                display_name = manifest.name;
                version_name = manifest.version_name;
                version_code = parse_version_code(manifest.version_code);

                for split in manifest.split_apks {
                    let rel = validate_relative_zip_path(&split.file)?;
                    let full = temp_dir.path().join(&rel);
                    if !full.is_file() {
                        return Err(GuestError::Install {
                            kind: InstallErrorKind::InvalidBundle,
                            detail: format!("manifest references missing split '{}'", split.file),
                        });
                    }
                    let id_hint = split.id.unwrap_or_default();
                    apk_candidates.push((id_hint, full));
                }

                for exp in manifest.expansions {
                    let rel = validate_relative_zip_path(&exp.file)?;
                    let local_path = temp_dir.path().join(&rel);
                    if !local_path.is_file() {
                        return Err(GuestError::Install {
                            kind: InstallErrorKind::ObbFailed,
                            detail: format!("manifest references missing OBB '{}'", exp.file),
                        });
                    }
                    let obb = build_obb_entry_from_manifest(
                        local_path,
                        package_name.as_deref(),
                        exp.install_path.as_deref(),
                        &rel,
                    )?;
                    seen_obbs.insert(obb.guest_path.clone());
                    obb_files.push(obb);
                }
            }
        }
        BundleFormat::Apkm => {
            let info_path = temp_dir.path().join("info.json");
            if info_path.is_file() {
                let raw = fs::read_to_string(&info_path)
                    .map_err(|source| GuestError::io_path(&info_path, source))?;
                let info: ApkmInfo = serde_json::from_str(&raw)?;
                if let Some(pkg) = info.pname.as_deref() {
                    validate_package_id(pkg)?;
                    package_name = Some(pkg.to_string());
                }
                display_name = info.app_name;
                version_name = info.version;
                version_code = parse_version_code(info.versioncode);
            }
        }
        BundleFormat::Apks | BundleFormat::Apk => {}
    }

    if apk_candidates.is_empty() {
        for (rel, path) in &extracted_files {
            if is_extension(rel, "apk") {
                let stem = rel
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                apk_candidates.push((stem, path.clone()));
            }
        }
    }

    for (rel, path) in &extracted_files {
        if is_extension(rel, "obb") {
            if let Some(obb) = build_obb_entry_from_rel_path(path.clone(), rel, package_name.as_deref())? {
                if seen_obbs.insert(obb.guest_path.clone()) {
                    obb_files.push(obb);
                }
            }
        }
    }

    check_arm32(apk_candidates.iter().map(|(_, p)| p.as_path()), target_abis)?;
    let apk_files = select_compatible_apks(apk_candidates, target_abis)?;
    if apk_files.is_empty() {
        return Err(GuestError::Install {
            kind: InstallErrorKind::InvalidBundle,
            detail: "bundle does not contain any installable APK files".to_string(),
        });
    }

    Ok(ExtractedBundle {
        temp_dir,
        package_name,
        display_name,
        version_name,
        version_code,
        apk_files,
        obb_files,
    })
}

/// Maps Android `pm` / `adb install` failure strings into typed [`InstallErrorKind`] variants.
pub fn parse_install_error(output: &str) -> InstallErrorKind {
    let upper = output.to_ascii_uppercase();

    if upper.contains("INSTALL_FAILED_NO_MATCHING_ABIS")
        || upper.contains("INSTALL_FAILED_CPU_ABI_INCOMPATIBLE")
    {
        return InstallErrorKind::AbiIncompatible;
    }
    if upper.contains("INSTALL_FAILED_INSUFFICIENT_STORAGE")
        || upper.contains("INSTALL_FAILED_INVALID_INSTALL_LOCATION")
        || upper.contains("INSTALL_FAILED_MEDIA_UNAVAILABLE")
    {
        return InstallErrorKind::InsufficientGuestStorage;
    }
    if upper.contains("INSTALL_FAILED_VERSION_DOWNGRADE")
        || upper.contains("INSTALL_FAILED_PERMISSION_MODEL_DOWNGRADE")
    {
        return InstallErrorKind::VersionDowngrade;
    }
    if upper.contains("INSTALL_FAILED_OLDER_SDK") || upper.contains("INSTALL_FAILED_NEWER_SDK") {
        return InstallErrorKind::SdkIncompatible;
    }
    if upper.contains("INSTALL_FAILED_UPDATE_INCOMPATIBLE")
        || upper.contains("INSTALL_FAILED_SHARED_USER_INCOMPATIBLE")
        || upper.contains("INSTALL_FAILED_NO_SHARED_USER")
    {
        return InstallErrorKind::SignatureMismatch;
    }
    if upper.contains("INSTALL_FAILED_ALREADY_EXISTS")
        || upper.contains("INSTALL_FAILED_DUPLICATE_PACKAGE")
        || upper.contains("INSTALL_FAILED_DUPLICATE_PERMISSION")
        || upper.contains("INSTALL_FAILED_CONFLICTING_PROVIDER")
    {
        return InstallErrorKind::AlreadyExists;
    }
    if upper.contains("INSTALL_FAILED_MISSING_SHARED_LIBRARY")
        || upper.contains("INSTALL_FAILED_MISSING_FEATURE")
    {
        return InstallErrorKind::MissingFeature;
    }
    if upper.contains("INSTALL_FAILED_INVALID_APK")
        || upper.contains("INSTALL_PARSE_FAILED_")
    {
        return InstallErrorKind::InvalidArchive;
    }
    if upper.contains("INSTALL_FAILED_INVALID_URI") {
        return InstallErrorKind::TransferFailed;
    }
    if upper.contains("INVALID_XAPK") {
        return InstallErrorKind::InvalidBundle;
    }
    if upper.contains("EXPANSION_FILE") {
        return InstallErrorKind::ObbFailed;
    }
    if upper.contains("ALREADY_IN_PROGRESS") || upper.contains("INSTALL_BUSY") {
        return InstallErrorKind::AlreadyInProgress;
    }
    if upper.contains("GUEST_NOT_READY") || upper.contains("DEVICE OFFLINE") {
        return InstallErrorKind::GuestNotReady;
    }
    if upper.contains("NO SPACE LEFT ON DEVICE") || upper.contains("ENOSPC") {
        return InstallErrorKind::HostDiskFull;
    }

    InstallErrorKind::Other(extract_numeric_code(output).unwrap_or(-1))
}

fn validate_relative_zip_path(raw: &str) -> GuestResult<PathBuf> {
    if raw.is_empty() || raw.contains('\0') {
        return Err(GuestError::PathTraversal {
            entry: raw.to_string(),
        });
    }
    // Reject Windows-style separators and traversal sequences before Path::components inspects them.
    if raw.contains('\\') || raw.starts_with('/') {
        return Err(GuestError::PathTraversal {
            entry: raw.to_string(),
        });
    }
    let mut clean = PathBuf::new();
    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(GuestError::PathTraversal {
                    entry: raw.to_string(),
                });
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err(GuestError::PathTraversal {
            entry: raw.to_string(),
        });
    }
    Ok(clean)
}

fn build_obb_entry_from_manifest(
    local_path: PathBuf,
    manifest_pkg: Option<&str>,
    install_path: Option<&str>,
    rel_file: &Path,
) -> GuestResult<ObbEntry> {
    let filename = rel_file
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GuestError::Install {
            kind: InstallErrorKind::ObbFailed,
            detail: format!("invalid OBB filename in '{}'", rel_file.display()),
        })?
        .to_string();

    if let Some(target) = install_path {
        let rel_target = validate_relative_zip_path(target)?;
        let components: Vec<&str> = rel_target
            .components()
            .filter_map(|c| match c {
                Component::Normal(s) => s.to_str(),
                _ => None,
            })
            .collect();
        if components.len() >= 4
            && components[0].eq_ignore_ascii_case("Android")
            && components[1].eq_ignore_ascii_case("obb")
        {
            let pkg = components[2];
            validate_package_id(pkg)?;
            let target_file = components[3];
            let guest_path = format!("/sdcard/Android/obb/{pkg}/{target_file}");
            return Ok(ObbEntry {
                local_path,
                package_name: pkg.to_string(),
                filename: target_file.to_string(),
                guest_path,
            });
        }
        return Err(GuestError::PathTraversal {
            entry: target.to_string(),
        });
    }

    let pkg = manifest_pkg.ok_or_else(|| GuestError::Install {
        kind: InstallErrorKind::ObbFailed,
        detail: "OBB entry lacks package name".to_string(),
    })?;
    validate_package_id(pkg)?;
    let guest_path = format!("/sdcard/Android/obb/{pkg}/{filename}");
    Ok(ObbEntry {
        local_path,
        package_name: pkg.to_string(),
        filename,
        guest_path,
    })
}

fn build_obb_entry_from_rel_path(
    local_path: PathBuf,
    rel: &Path,
    manifest_pkg: Option<&str>,
) -> GuestResult<Option<ObbEntry>> {
    let components: Vec<&str> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let filename = match components.last() {
        Some(name) if !name.is_empty() => (*name).to_string(),
        _ => return Ok(None),
    };

    let pkg = if components.len() >= 4
        && components[0].eq_ignore_ascii_case("Android")
        && components[1].eq_ignore_ascii_case("obb")
    {
        components[2].to_string()
    } else if let Some(pkg) = manifest_pkg {
        pkg.to_string()
    } else {
        return Ok(None);
    };
    validate_package_id(&pkg)?;
    let guest_path = format!("/sdcard/Android/obb/{pkg}/{filename}");
    Ok(Some(ObbEntry {
        local_path,
        package_name: pkg,
        filename,
        guest_path,
    }))
}

fn select_compatible_apks(
    candidates: Vec<(String, PathBuf)>,
    target_abis: &[&str],
) -> GuestResult<Vec<PathBuf>> {
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut non_abi = Vec::new();
    let mut abi_splits: Vec<(String, PathBuf)> = Vec::new();

    for (hint, path) in candidates {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let hint_lower = hint.to_ascii_lowercase();
        let matched_abi = KNOWN_ABIS.iter().find(|abi| {
            let underscored = abi.replace('-', "_");
            stem.contains(*abi)
                || stem.contains(&underscored)
                || hint_lower.contains(*abi)
                || hint_lower.contains(&underscored)
        });
        if let Some(abi) = matched_abi {
            abi_splits.push(((*abi).to_string(), path));
        } else {
            non_abi.push(path);
        }
    }

    let mut selected = non_abi;
    if !abi_splits.is_empty() {
        if target_abis.is_empty() {
            for (_, path) in abi_splits {
                selected.push(path);
            }
        } else {
            let mut matched_any = false;
            for target in target_abis {
                let target_norm = target.to_ascii_lowercase();
                for (abi, path) in &abi_splits {
                    if *abi == target_norm {
                        selected.push(path.clone());
                        matched_any = true;
                        break;
                    }
                }
                if matched_any {
                    break;
                }
            }
            if !matched_any {
                return Err(GuestError::Install {
                    kind: InstallErrorKind::AbiIncompatible,
                    detail: format!(
                        "bundle splits do not match instance ABIs ({})",
                        target_abis.join(", ")
                    ),
                });
            }
        }
    }

    // Install base.apk first for readability and determinism.
    selected.sort_by_key(|p| {
        let is_base = p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case("base.apk"));
        (!is_base, p.to_path_buf())
    });
    selected.dedup();
    Ok(selected)
}

fn push_and_verify_obb(adb: &AdbClient, obb: &ObbEntry) -> GuestResult<()> {
    let dir = format!("/sdcard/Android/obb/{}", obb.package_name);
    let local_size = fs::metadata(&obb.local_path)
        .map_err(|source| GuestError::io_path(&obb.local_path, source))?
        .len();

    adb.shell_timeout(&["mkdir", "-p", &dir], PROBE_TIMEOUT)
        .map_err(|err| GuestError::Install {
            kind: InstallErrorKind::ObbFailed,
            detail: format!("failed to create OBB directory {dir}: {err}"),
        })?;

    if let Err(err) = adb.push(&obb.local_path, &obb.guest_path, OBB_PUSH_TIMEOUT) {
        cleanup_remote_obb(adb, &obb.guest_path);
        return Err(GuestError::Install {
            kind: InstallErrorKind::ObbFailed,
            detail: format!("failed to push OBB {}: {err}", obb.filename),
        });
    }

    let size_cmd = format!("stat -c %s {}", shell_quote(&obb.guest_path));
    let remote_size = adb
        .shell_raw(&size_cmd, PROBE_TIMEOUT)
        .ok()
        .and_then(|out| out.trim().parse::<u64>().ok());
    if remote_size != Some(local_size) {
        cleanup_remote_obb(adb, &obb.guest_path);
        return Err(GuestError::Install {
            kind: InstallErrorKind::ObbFailed,
            detail: format!(
                "OBB size mismatch for {}: local {local_size} bytes, guest {:?}",
                obb.filename, remote_size
            ),
        });
    }
    Ok(())
}

fn cleanup_remote_obb(adb: &AdbClient, guest_path: &str) {
    if let Err(err) = adb.shell_timeout(&["rm", "-f", guest_path], PROBE_TIMEOUT) {
        tracing::warn!(?err, guest_path, "failed to remove partial OBB file");
    }
}

fn verify_package_installed(adb: &AdbClient, package_id: &str) -> bool {
    if validate_package_id(package_id).is_err() {
        return false;
    }
    matches!(
        adb.shell_timeout(&["pm", "path", package_id], PROBE_TIMEOUT),
        Ok(out) if out.contains("package:")
    )
}

fn ensure_regular_file(path: &Path) -> GuestResult<()> {
    let meta = fs::metadata(path).map_err(|source| GuestError::io_path(path, source))?;
    if !meta.is_file() {
        return Err(GuestError::InvalidPath {
            path: path.to_path_buf(),
            reason: "expected a regular package file".to_string(),
        });
    }
    Ok(())
}

fn check_free_space(dir: &Path, uncompressed_bytes: u64) -> GuestResult<()> {
    let required = uncompressed_bytes.saturating_mul(12) / 10;
    let available = fs2::available_space(dir).map_err(|source| GuestError::io_path(dir, source))?;
    if available < required {
        return Err(GuestError::Install {
            kind: InstallErrorKind::HostDiskFull,
            detail: format!(
                "need {required} bytes free in {} for extraction, {available} bytes available",
                dir.display()
            ),
        });
    }
    Ok(())
}

fn check_cancelled(cancel: Option<&AtomicBool>) -> GuestResult<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(GuestError::InstallCancelled);
    }
    Ok(())
}

fn emit_progress(
    tx: Option<&Sender<InstallProgress>>,
    package_name: &str,
    stage: InstallStage,
    fraction: f32,
) {
    if let Some(sender) = tx {
        let msg = InstallProgress {
            package_name: package_name.to_string(),
            stage,
            fraction: fraction.clamp(0.0, 1.0),
            queued_count: 0,
        };
        if let Err(err) = sender.try_send(msg) {
            tracing::debug!(?err, "install progress receiver dropped or full");
        }
    }
}

fn is_extension(path: &Path, expected: &str) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(expected))
}

fn parse_version_code(value: Option<serde_json::Value>) -> Option<u64> {
    match value? {
        serde_json::Value::Number(num) => num.as_u64(),
        serde_json::Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn extract_numeric_code(output: &str) -> Option<i32> {
    let start = output.find('[')?;
    let end = output[start..].find(']')? + start;
    let inside = output[start + 1..end].trim();
    if let Ok(code) = inside.parse::<i32>() {
        return Some(code);
    }
    inside
        .split(':')
        .next()
        .and_then(|part| part.trim().parse::<i32>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use zip::write::SimpleFileOptions;
    use zip::ZipWriter;

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let opts = SimpleFileOptions::default();
        for (name, bytes) in entries {
            writer.start_file(*name, opts).expect("start entry");
            writer.write_all(bytes).expect("write entry");
        }
        writer.finish().expect("finish zip");
    }

    #[test]
    fn rejects_only_arm32_on_android17_including_split_bundles() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("base.apk");
        let arm = tmp.path().join("config.armeabi_v7a.apk");
        let bundle = tmp.path().join("game.xapk");
        write_zip(&base, &[("classes.dex", b"dex")]);
        write_zip(&arm, &[("lib/armeabi-v7a/game.so", b"elf")]);
        let base_bytes = fs::read(&base).unwrap();
        let arm_bytes = fs::read(&arm).unwrap();
        write_zip(
            &bundle,
            &[
                ("base.apk", &base_bytes),
                ("config.armeabi_v7a.apk", &arm_bytes),
            ],
        );
        assert!(extract_bundle(&bundle, ANDROID13_ABIS).is_ok());
        let err = extract_bundle(&bundle, ANDROID17_ABIS).err().unwrap();
        assert_eq!(err.i18n_key(), "install.err_arm32_a17");
        for path in [&arm, &bundle] {
            let result =
                PackageInstaller::new().install_if_ready(None, path, ANDROID17_ABIS, None, None);
            assert_eq!(result.unwrap_err().i18n_key(), "install.err_arm32_a17");
        }
        assert!(check_arm32([base.as_path()], ANDROID17_ABIS).is_ok());
        for abi in ANDROID17_ABIS {
            write_zip(&base, &[(&format!("lib/{abi}/game.so"), b"elf")]);
            assert!(check_arm32([arm.as_path(), base.as_path()], ANDROID17_ABIS).is_ok());
        }
    }

    #[test]
    fn extracts_valid_xapk_splits_and_obb() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let xapk_path = tmp.path().join("game.xapk");
        let manifest = r#"{
            "package_name": "com.example.racer",
            "name": "Example Racer",
            "version_code": "42",
            "version_name": "1.2.3",
            "split_apks": [
                {"file": "base.apk", "id": "base"},
                {"file": "config.arm64_v8a.apk", "id": "config.arm64_v8a"},
                {"file": "config.x86_64.apk", "id": "config.x86_64"}
            ],
            "expansions": [
                {"file": "Android/obb/com.example.racer/main.42.com.example.racer.obb",
                 "install_path": "Android/obb/com.example.racer/main.42.com.example.racer.obb"}
            ]
        }"#;
        write_zip(
            &xapk_path,
            &[
                ("manifest.json", manifest.as_bytes()),
                ("base.apk", b"PKbase"),
                ("config.arm64_v8a.apk", b"PKarm64"),
                ("config.x86_64.apk", b"PKx86_64"),
                (
                    "Android/obb/com.example.racer/main.42.com.example.racer.obb",
                    b"OBBDATA",
                ),
            ],
        );

        let bundle = extract_bundle(&xapk_path, &["x86_64", "arm64-v8a"]).expect("extract xapk");
        assert_eq!(bundle.package_name.as_deref(), Some("com.example.racer"));
        assert_eq!(bundle.version_code, Some(42));
        assert_eq!(bundle.apk_files.len(), 2);
        assert!(bundle.apk_files[0].ends_with("base.apk"));
        assert!(bundle.apk_files[1].ends_with("config.x86_64.apk"));
        assert_eq!(bundle.obb_files.len(), 1);
        assert_eq!(
            bundle.obb_files[0].guest_path,
            "/sdcard/Android/obb/com.example.racer/main.42.com.example.racer.obb"
        );
        let temp_path = bundle.temp_dir.path().to_path_buf();
        drop(bundle);
        assert!(!temp_path.exists());
    }

    #[test]
    fn extracts_valid_apkm_and_filters_abi() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let apkm_path = tmp.path().join("app.apkm");
        let info = r#"{"pname":"com.example.shooter","app_name":"Shooter","version":"2.0","versioncode":200}"#;
        write_zip(
            &apkm_path,
            &[
                ("info.json", info.as_bytes()),
                ("base.apk", b"PKbase"),
                ("split_config.arm64_v8a.apk", b"PKarm64"),
                ("split_config.en.apk", b"PKen"),
            ],
        );

        let bundle = extract_bundle(&apkm_path, &["arm64-v8a"]).expect("extract apkm");
        assert_eq!(bundle.package_name.as_deref(), Some("com.example.shooter"));
        assert_eq!(bundle.apk_files.len(), 3);

        let incompatible = extract_bundle(&apkm_path, &["x86"]).err().expect("abi mismatch");
        assert!(matches!(
            incompatible,
            GuestError::Install {
                kind: InstallErrorKind::AbiIncompatible,
                ..
            }
        ));
    }

    #[test]
    fn rejects_zip_slip_path_traversal() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let evil_path = tmp.path().join("evil.xapk");
        write_zip(&evil_path, &[("../evil.apk", b"malicious")]);

        let err = extract_bundle(&evil_path, &[]).err().expect("reject traversal");
        assert!(matches!(err, GuestError::PathTraversal { .. }));

        let evil_manifest = tmp.path().join("evil_manifest.xapk");
        let manifest = r#"{
            "package_name": "com.example.bad",
            "split_apks": [{"file": "../../escape.apk"}]
        }"#;
        write_zip(
            &evil_manifest,
            &[("manifest.json", manifest.as_bytes())],
        );
        let err = extract_bundle(&evil_manifest, &[])
            .err()
            .expect("reject manifest traversal");
        assert!(matches!(err, GuestError::PathTraversal { .. }));
    }

    #[test]
    fn maps_install_failed_codes_accurately() {
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_NO_MATCHING_ABIS: Failed to extract native libraries]"),
            InstallErrorKind::AbiIncompatible
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_INSUFFICIENT_STORAGE]"),
            InstallErrorKind::InsufficientGuestStorage
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_VERSION_DOWNGRADE]"),
            InstallErrorKind::VersionDowngrade
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_INVALID_APK: corrupt]"),
            InstallErrorKind::InvalidArchive
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_PARSE_FAILED_NO_CERTIFICATES]"),
            InstallErrorKind::InvalidArchive
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_OLDER_SDK]"),
            InstallErrorKind::SdkIncompatible
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_UPDATE_INCOMPATIBLE]"),
            InstallErrorKind::SignatureMismatch
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_ALREADY_EXISTS]"),
            InstallErrorKind::AlreadyExists
        );
        assert_eq!(
            parse_install_error("Failure [INSTALL_FAILED_MISSING_FEATURE]"),
            InstallErrorKind::MissingFeature
        );
        assert_eq!(
            parse_install_error("Failure [-42]"),
            InstallErrorKind::Other(-42)
        );
    }

    #[test]
    fn busy_guard_prevents_concurrent_install() {
        let installer = PackageInstaller::new();
        let _guard = BusyGuard::try_acquire(&installer.busy).expect("first lock");
        assert!(installer.is_busy());
        let second = BusyGuard::try_acquire(&installer.busy);
        assert!(matches!(second, Err(GuestError::InstallBusy)));
        drop(_guard);
        assert!(!installer.is_busy());
    }
}
