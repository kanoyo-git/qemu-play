//! Ready-to-boot prebuilt runtime image provisioning with SHA-256 verification and zstd
//! decompression. Avoids downloading full upstream ISOs and running local C/NDK/ext4 builds
//! when a matching prebuilt bundle is available locally or from GitHub Releases.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use qp_core::paths::AppPaths;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::tempdir_in;

use super::{
    a17, require_tool, run_checked, sha256_file, teto_a13_overlay_stamp, ProvisionProgress,
    ProvisionStage, GKI61_BZIMAGE, INITRD_A17_SCHEMA_VERSION, INITRD_SCHEMA_VERSION,
    QEMUPLAY_A17_KERNEL_FILENAME, QEMUPLAY_KERNEL_FILENAME, TETO_OVERLAY_FILENAME,
    TETO_OVERLAY_STAMP,
};
use crate::{QemuError, QemuResult};

pub const PREBUILT_MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_PREBUILT_BASE_URL: &str =
    "https://github.com/kanoyo-git/qemu-play/releases/download/images-v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrebuiltRole {
    System,
    Initrd,
    Bridge,
    Gapps,
    Kernel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrebuiltCompression {
    None,
    Zstd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrebuiltFile {
    pub role: PrebuiltRole,
    pub filename: String,
    pub url: String,
    /// Optional ordered list of chunk URLs concatenated before SHA-256 verification and
    /// decompression (allows files >2 GiB such as `system_a17.efs.zst` on GitHub Releases).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<String>,
    pub compression: PrebuiltCompression,
    pub compressed_bytes: u64,
    pub compressed_sha256: String,
    pub uncompressed_bytes: u64,
    pub uncompressed_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrebuiltManifest {
    pub schema_version: u32,
    pub api_level: u32,
    pub initrd_schema_version: u32,
    pub files: Vec<PrebuiltFile>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ManifestSource {
    LocalFile(PathBuf),
    HttpUrl(String),
}

impl ManifestSource {
    fn resolve_entry_url(&self, entry_url: &str) -> ManifestSource {
        if entry_url.starts_with("http://") || entry_url.starts_with("https://") {
            return ManifestSource::HttpUrl(entry_url.to_string());
        }
        if let Some(rest) = entry_url.strip_prefix("file://") {
            return ManifestSource::LocalFile(PathBuf::from(rest));
        }
        match self {
            ManifestSource::LocalFile(path) => {
                let base = path.parent().unwrap_or_else(|| Path::new("."));
                ManifestSource::LocalFile(base.join(entry_url))
            }
            ManifestSource::HttpUrl(url) => {
                let base = url
                    .rsplit_once('/')
                    .map(|(prefix, _)| prefix)
                    .unwrap_or(url.as_str());
                ManifestSource::HttpUrl(format!("{base}/{entry_url}"))
            }
        }
    }

    fn display_str(&self) -> String {
        match self {
            ManifestSource::LocalFile(p) => p.display().to_string(),
            ManifestSource::HttpUrl(u) => u.clone(),
        }
    }
}

fn is_valid_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains("..")
        && name != "."
}

fn expected_initrd_schema(api_level: u32) -> Option<u32> {
    match api_level {
        33 => Some(INITRD_SCHEMA_VERSION),
        37 => Some(INITRD_A17_SCHEMA_VERSION),
        _ => None,
    }
}

impl PrebuiltManifest {
    pub fn validate(&self, expected_api_level: u32) -> Result<(), String> {
        if self.schema_version != PREBUILT_MANIFEST_SCHEMA_VERSION {
            return Err(format!(
                "unsupported prebuilt manifest schema_version {} (expected {PREBUILT_MANIFEST_SCHEMA_VERSION})",
                self.schema_version
            ));
        }
        if self.api_level != expected_api_level {
            return Err(format!(
                "manifest api_level {} does not match requested api_level {expected_api_level}",
                self.api_level
            ));
        }
        let expected_initrd = expected_initrd_schema(expected_api_level)
            .ok_or_else(|| format!("unsupported api_level {expected_api_level}"))?;
        if self.initrd_schema_version != expected_initrd {
            return Err(format!(
                "stale prebuilt initrd_schema_version {} (expected {expected_initrd})",
                self.initrd_schema_version
            ));
        }
        if self.files.is_empty() {
            return Err("prebuilt manifest contains no files".to_string());
        }

        let required: &[PrebuiltRole] = match expected_api_level {
            33 => &[
                PrebuiltRole::System,
                PrebuiltRole::Initrd,
                PrebuiltRole::Bridge,
                PrebuiltRole::Kernel,
            ],
            37 => &[
                PrebuiltRole::System,
                PrebuiltRole::Initrd,
                PrebuiltRole::Bridge,
                PrebuiltRole::Gapps,
                PrebuiltRole::Kernel,
            ],
            _ => return Err(format!("unsupported api_level {expected_api_level}")),
        };

        for role in required {
            if !self.files.iter().any(|f| f.role == *role) {
                return Err(format!("prebuilt manifest missing required role {role:?}"));
            }
        }
        for file in &self.files {
            if !is_safe_filename(&file.filename) {
                return Err(format!("unsafe prebuilt filename '{}'", file.filename));
            }
            if file.url.trim().is_empty() && file.parts.is_empty() {
                return Err(format!("empty URL for '{}'", file.filename));
            }
            if file.parts.iter().any(|p| p.trim().is_empty()) {
                return Err(format!("empty part URL for '{}'", file.filename));
            }
            if file.compressed_bytes == 0 || file.uncompressed_bytes == 0 {
                return Err(format!("zero byte size for '{}'", file.filename));
            }
            if !is_valid_sha256_hex(&file.compressed_sha256)
                || !is_valid_sha256_hex(&file.uncompressed_sha256)
            {
                return Err(format!("invalid sha256 digest for '{}'", file.filename));
            }
            if file.compression == PrebuiltCompression::None
                && (file.compressed_bytes != file.uncompressed_bytes
                    || !file
                        .compressed_sha256
                        .eq_ignore_ascii_case(&file.uncompressed_sha256))
            {
                return Err(format!(
                    "uncompressed entry '{}' has mismatched compressed/uncompressed metadata",
                    file.filename
                ));
            }
        }
        Ok(())
    }
}

fn manifest_filename(api_level: u32) -> &'static str {
    match api_level {
        37 => "manifest-a17.json",
        _ => "manifest-a13.json",
    }
}

fn prebuilt_disabled_by_env() -> bool {
    std::env::var("QEMUPLAY_DISABLE_PREBUILT")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn parse_env_source(raw: &str) -> ManifestSource {
    if raw.starts_with("http://") || raw.starts_with("https://") {
        ManifestSource::HttpUrl(raw.to_string())
    } else if let Some(path) = raw.strip_prefix("file://") {
        ManifestSource::LocalFile(PathBuf::from(path))
    } else {
        ManifestSource::LocalFile(PathBuf::from(raw))
    }
}

fn discover_manifest_candidates(paths: &AppPaths, api_level: u32) -> (Vec<ManifestSource>, bool) {
    let fname = manifest_filename(api_level);
    let env_key = if api_level == 37 {
        "QEMUPLAY_IMAGE_MANIFEST_A17"
    } else {
        "QEMUPLAY_IMAGE_MANIFEST_A13"
    };
    if let Ok(explicit) = std::env::var(env_key) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            return (vec![parse_env_source(trimmed)], true);
        }
    }
    if prebuilt_disabled_by_env() {
        return (Vec::new(), false);
    }

    let mut out = Vec::new();
    if let Ok(base) = std::env::var("QEMUPLAY_IMAGES_BASE_URL") {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                out.push(ManifestSource::HttpUrl(format!("{trimmed}/{fname}")));
            } else {
                let p = trimmed.strip_prefix("file://").unwrap_or(trimmed);
                out.push(ManifestSource::LocalFile(PathBuf::from(p).join(fname)));
            }
            return (out, true);
        }
    }

    let sub = format!("api{api_level}");
    for dir in local_prebuilt_dirs(paths, &sub) {
        let cand = dir.join(fname);
        if cand.is_file() {
            out.push(ManifestSource::LocalFile(cand));
        }
    }

    out.push(ManifestSource::HttpUrl(format!(
        "{DEFAULT_PREBUILT_BASE_URL}/{fname}"
    )));
    (out, false)
}

fn local_prebuilt_dirs(paths: &AppPaths, api_subdir: &str) -> Vec<PathBuf> {
    let mut dirs = vec![
        paths.cache_dir.join("prebuilt").join(api_subdir),
        paths.cache_dir.join("prebuilt"),
    ];
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            dirs.push(exe_dir.join("prebuilt").join(api_subdir));
            dirs.push(exe_dir.join("prebuilt"));
            if let Some(parent) = exe_dir.parent() {
                dirs.push(parent.join("share/qemuplay/prebuilt").join(api_subdir));
            }
        }
    }
    dirs.push(PathBuf::from("/usr/share/qemuplay/prebuilt").join(api_subdir));
    dirs
}

fn fetch_manifest(source: &ManifestSource) -> Result<PrebuiltManifest, String> {
    let text = match source {
        ManifestSource::LocalFile(path) => fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?,
        ManifestSource::HttpUrl(url) => {
            let client = reqwest::blocking::Client::builder()
                .user_agent("QemuPlay/0.1")
                .connect_timeout(Duration::from_secs(4))
                .timeout(Duration::from_secs(8))
                .build()
                .map_err(|e| format!("HTTP client error: {e}"))?;
            let resp = client
                .get(url)
                .send()
                .map_err(|e| format!("manifest fetch failed for {url}: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("HTTP {} for {url}", resp.status()));
            }
            resp.text()
                .map_err(|e| format!("manifest body read failed: {e}"))?
        }
    };
    serde_json::from_str::<PrebuiltManifest>(&text)
        .map_err(|e| format!("invalid manifest JSON ({}): {e}", source.display_str()))
}

struct HashedWriter<'a> {
    out: File,
    dst: &'a Path,
    hasher: Sha256,
    written_bytes: u64,
    artifact_name: &'a str,
    expected_bytes: u64,
    base_downloaded: u64,
    bundle_total_bytes: u64,
}

impl<'a> HashedWriter<'a> {
    fn append_reader<R: Read>(
        &mut self,
        reader: &mut R,
        on_progress: &mut dyn FnMut(ProvisionProgress),
    ) -> QemuResult<()> {
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = reader
                .read(&mut buf)
                .map_err(|err| QemuError::io_path(self.dst, err))?;
            if n == 0 {
                break;
            }
            self.out
                .write_all(&buf[..n])
                .map_err(|err| QemuError::io_path(self.dst, err))?;
            self.hasher.update(&buf[..n]);
            self.written_bytes += n as u64;
            let agg = self.base_downloaded.saturating_add(self.written_bytes);
            let fraction = if self.bundle_total_bytes > 0 {
                (agg as f64 / self.bundle_total_bytes as f64).clamp(0.0, 1.0) as f32
            } else if self.expected_bytes > 0 {
                (self.written_bytes as f64 / self.expected_bytes as f64).clamp(0.0, 1.0) as f32
            } else {
                0.0
            };
            on_progress(ProvisionProgress {
                stage: ProvisionStage::Downloading,
                artifact: self.artifact_name.to_string(),
                downloaded_bytes: agg,
                total_bytes: Some(self.bundle_total_bytes.max(self.expected_bytes)),
                fraction,
            });
        }
        Ok(())
    }

    fn finish(self) -> QemuResult<(u64, String)> {
        self.out
            .sync_all()
            .map_err(|err| QemuError::io_path(self.dst, err))?;
        Ok((self.written_bytes, hex::encode(self.hasher.finalize())))
    }
}

fn fetch_and_verify_entry(
    entry: &PrebuiltFile,
    manifest_source: &ManifestSource,
    stage_dir: &Path,
    base_downloaded: u64,
    bundle_total_bytes: u64,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<PathBuf> {
    let archive_path = stage_dir.join(format!("{}.archive", entry.filename));
    let mut writer = HashedWriter {
        out: File::create(&archive_path).map_err(|err| QemuError::io_path(&archive_path, err))?,
        dst: &archive_path,
        hasher: Sha256::new(),
        written_bytes: 0,
        artifact_name: &entry.filename,
        expected_bytes: entry.compressed_bytes,
        base_downloaded,
        bundle_total_bytes,
    };

    let part_urls: Vec<&str> = if entry.parts.is_empty() {
        vec![entry.url.as_str()]
    } else {
        entry.parts.iter().map(String::as_str).collect()
    };

    for part_url in part_urls {
        let source = manifest_source.resolve_entry_url(part_url);
        match source {
            ManifestSource::LocalFile(path) => {
                let mut f = File::open(&path).map_err(|err| QemuError::io_path(&path, err))?;
                writer.append_reader(&mut f, on_progress)?;
            }
            ManifestSource::HttpUrl(url) => {
                let client = reqwest::blocking::Client::builder()
                    .user_agent("QemuPlay/0.1")
                    .connect_timeout(Duration::from_secs(10))
                    .build()
                    .map_err(|err| QemuError::DownloadFailed {
                        artifact: entry.filename.clone(),
                        url: url.clone(),
                        detail: err.to_string(),
                    })?;
                let mut resp = client
                    .get(&url)
                    .send()
                    .map_err(|err| QemuError::DownloadFailed {
                        artifact: entry.filename.clone(),
                        url: url.clone(),
                        detail: err.to_string(),
                    })?;
                if !resp.status().is_success() {
                    return Err(QemuError::DownloadFailed {
                        artifact: entry.filename.clone(),
                        url: url.clone(),
                        detail: format!("HTTP {}", resp.status()),
                    });
                }
                writer.append_reader(&mut resp, on_progress)?;
            }
        }
    }
    let (actual_bytes, actual_sha) = writer.finish()?;

    if actual_bytes != entry.compressed_bytes {
        let _ = fs::remove_file(&archive_path);
        return Err(QemuError::SizeMismatch {
            artifact: entry.filename.clone(),
            expected: entry.compressed_bytes,
            actual: actual_bytes,
        });
    }
    if !actual_sha.eq_ignore_ascii_case(&entry.compressed_sha256) {
        let _ = fs::remove_file(&archive_path);
        return Err(QemuError::ChecksumMismatch {
            artifact: entry.filename.clone(),
            expected: entry.compressed_sha256.clone(),
            actual: actual_sha,
        });
    }

    let final_staged = match entry.compression {
        PrebuiltCompression::None => archive_path,
        PrebuiltCompression::Zstd => {
            on_progress(ProvisionProgress {
                stage: ProvisionStage::ExtractingIso,
                artifact: entry.filename.clone(),
                downloaded_bytes: base_downloaded.saturating_add(actual_bytes),
                total_bytes: Some(bundle_total_bytes),
                fraction: 0.95,
            });
            let out_path = stage_dir.join(format!("{}.raw", entry.filename));
            let zstd = require_tool("zstd")?;
            run_checked(
                Command::new(zstd)
                    .args(["-d", "-f", "--no-progress", "-o"])
                    .arg(&out_path)
                    .arg(&archive_path),
                "zstd-decompress",
            )?;
            let _ = fs::remove_file(&archive_path);

            let raw_len = fs::metadata(&out_path)
                .map_err(|err| QemuError::io_path(&out_path, err))?
                .len();
            if raw_len != entry.uncompressed_bytes {
                let _ = fs::remove_file(&out_path);
                return Err(QemuError::SizeMismatch {
                    artifact: entry.filename.clone(),
                    expected: entry.uncompressed_bytes,
                    actual: raw_len,
                });
            }
            let raw_sha = sha256_file(&out_path)?;
            if !raw_sha.eq_ignore_ascii_case(&entry.uncompressed_sha256) {
                let _ = fs::remove_file(&out_path);
                return Err(QemuError::ChecksumMismatch {
                    artifact: entry.filename.clone(),
                    expected: entry.uncompressed_sha256.clone(),
                    actual: raw_sha,
                });
            }
            out_path
        }
    };

    Ok(final_staged)
}

fn target_path_for_role(paths: &AppPaths, api_level: u32, entry: &PrebuiltFile) -> PathBuf {
    match (api_level, entry.role) {
        (33, PrebuiltRole::System) => paths.runtime_cache_dir().join("system.efs"),
        (33, PrebuiltRole::Initrd) => paths.runtime_cache_dir().join("initrd-gki61.img"),
        (33, PrebuiltRole::Bridge) => paths.runtime_cache_dir().join(TETO_OVERLAY_FILENAME),
        (33, PrebuiltRole::Kernel) => {
            if entry.filename == QEMUPLAY_KERNEL_FILENAME {
                paths.kernels_dir().join(QEMUPLAY_KERNEL_FILENAME)
            } else {
                paths.kernels_dir().join(GKI61_BZIMAGE.filename)
            }
        }
        (37, PrebuiltRole::System) => paths.a17_system(),
        (37, PrebuiltRole::Initrd) => paths.a17_initrd(),
        (37, PrebuiltRole::Bridge) => paths.a17_bridge(),
        (37, PrebuiltRole::Gapps) => paths.a17_gapps(),
        (37, PrebuiltRole::Kernel) => {
            if entry.filename == QEMUPLAY_A17_KERNEL_FILENAME {
                paths.kernels_dir().join(QEMUPLAY_A17_KERNEL_FILENAME)
            } else {
                paths.a17_kernel()
            }
        }
        _ => paths.runtime_cache_dir().join(&entry.filename),
    }
}

fn install_manifest(
    paths: &AppPaths,
    api_level: u32,
    manifest: &PrebuiltManifest,
    source: &ManifestSource,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<()> {
    let runtime_dir = paths.runtime_cache_dir();
    let kernels_dir = paths.kernels_dir();
    fs::create_dir_all(&runtime_dir).map_err(|err| QemuError::io_path(&runtime_dir, err))?;
    fs::create_dir_all(&kernels_dir).map_err(|err| QemuError::io_path(&kernels_dir, err))?;

    let stage_runtime =
        tempdir_in(&runtime_dir).map_err(|err| QemuError::io_path(&runtime_dir, err))?;
    let stage_kernels =
        tempdir_in(&kernels_dir).map_err(|err| QemuError::io_path(&kernels_dir, err))?;

    let total_compressed: u64 = manifest.files.iter().map(|f| f.compressed_bytes).sum();
    let mut downloaded_so_far = 0u64;
    let mut staged: Vec<(PrebuiltRole, PathBuf, PathBuf)> = Vec::with_capacity(manifest.files.len());

    for entry in &manifest.files {
        let stage_dir = if entry.role == PrebuiltRole::Kernel {
            stage_kernels.path()
        } else {
            stage_runtime.path()
        };
        let staged_path = fetch_and_verify_entry(
            entry,
            source,
            stage_dir,
            downloaded_so_far,
            total_compressed,
            on_progress,
        )?;
        downloaded_so_far = downloaded_so_far.saturating_add(entry.compressed_bytes);
        let target = target_path_for_role(paths, api_level, entry);
        staged.push((entry.role, staged_path, target));
    }

    // Publish all verified images atomically only after the entire bundle succeeds.
    if api_level == 37 {
        let mut kernel_dest = None;
        for (role, src, dst) in staged {
            if role == PrebuiltRole::Kernel {
                kernel_dest = Some(dst.clone());
            }
            fs::rename(&src, &dst).map_err(|err| QemuError::io_path(&dst, err))?;
        }
        a17::stamp_prebuilt_outputs(paths, kernel_dest.as_deref())?;
    } else {
        for (_role, src, dst) in staged {
            fs::rename(&src, &dst).map_err(|err| QemuError::io_path(&dst, err))?;
        }
        let stamp = teto_a13_overlay_stamp(paths)?;
        let stamp_path = runtime_dir.join(TETO_OVERLAY_STAMP);
        fs::write(&stamp_path, format!("{stamp}\n"))
            .map_err(|err| QemuError::io_path(&stamp_path, err))?;
    }

    Ok(())
}

/// Attempts to provision ready-to-boot runtime images from a local or remote prebuilt manifest.
///
/// Returns `Ok(true)` when the runtime images were installed and verified, `Ok(false)` when no
/// matching prebuilt manifest was available (caller should fall back to ISO provisioning), or
/// `Err` when an explicitly configured prebuilt manifest fails verification.
pub(super) fn try_provision_prebuilt(
    paths: &AppPaths,
    api_level: u32,
    on_progress: &mut dyn FnMut(ProvisionProgress),
) -> QemuResult<bool> {
    let (candidates, explicit) = discover_manifest_candidates(paths, api_level);
    if candidates.is_empty() {
        return Ok(false);
    }

    let mut last_err: Option<QemuError> = None;
    for source in candidates {
        on_progress(ProvisionProgress {
            stage: ProvisionStage::VerifyingCache,
            artifact: manifest_filename(api_level).to_string(),
            downloaded_bytes: 0,
            total_bytes: None,
            fraction: 0.0,
        });
        let manifest = match fetch_manifest(&source) {
            Ok(m) => m,
            Err(reason) => {
                tracing::debug!(
                    api_level,
                    source = %source.display_str(),
                    %reason,
                    "prebuilt manifest unavailable"
                );
                if explicit {
                    last_err = Some(QemuError::DownloadFailed {
                        artifact: manifest_filename(api_level).to_string(),
                        url: source.display_str(),
                        detail: reason,
                    });
                }
                continue;
            }
        };
        if let Err(reason) = manifest.validate(api_level) {
            tracing::warn!(
                api_level,
                source = %source.display_str(),
                %reason,
                "skipping incompatible prebuilt manifest"
            );
            if explicit {
                last_err = Some(QemuError::InitrdPatch(reason));
            }
            continue;
        }
        match install_manifest(paths, api_level, &manifest, &source, on_progress) {
            Ok(()) => {
                tracing::info!(
                    api_level,
                    source = %source.display_str(),
                    "provisioned ready-to-boot prebuilt runtime images"
                );
                return Ok(true);
            }
            Err(err) => {
                tracing::warn!(
                    api_level,
                    source = %source.display_str(),
                    ?err,
                    "prebuilt image install failed"
                );
                if explicit {
                    return Err(err);
                }
            }
        }
    }

    if let Some(err) = last_err {
        return Err(err);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provision::a17::a17_runtime_ready;
    use tempfile::tempdir;

    fn sha256_bytes(data: &[u8]) -> String {
        hex::encode(Sha256::digest(data))
    }

    fn compress_zstd(src: &Path, dst: &Path) {
        let status = Command::new("zstd")
            .args(["-q", "-1", "-f", "-o"])
            .arg(dst)
            .arg(src)
            .status()
            .expect("run zstd");
        assert!(status.success(), "zstd compression failed");
    }

    fn make_entry(
        dir: &Path,
        role: PrebuiltRole,
        filename: &str,
        raw: &[u8],
        use_zstd: bool,
    ) -> PrebuiltFile {
        let raw_path = dir.join(format!("{filename}.src"));
        fs::write(&raw_path, raw).unwrap();
        let uncomp_sha = sha256_bytes(raw);
        let (url, compression, comp_bytes, comp_sha) = if use_zstd {
            let zst_name = format!("{filename}.zst");
            let zst_path = dir.join(&zst_name);
            compress_zstd(&raw_path, &zst_path);
            let comp = fs::read(&zst_path).unwrap();
            (
                zst_name,
                PrebuiltCompression::Zstd,
                comp.len() as u64,
                sha256_bytes(&comp),
            )
        } else {
            let plain_path = dir.join(filename);
            fs::write(&plain_path, raw).unwrap();
            (
                filename.to_string(),
                PrebuiltCompression::None,
                raw.len() as u64,
                uncomp_sha.clone(),
            )
        };
        let _ = fs::remove_file(&raw_path);
        PrebuiltFile {
            role,
            filename: filename.to_string(),
            url,
            parts: Vec::new(),
            compression,
            compressed_bytes: comp_bytes,
            compressed_sha256: comp_sha,
            uncompressed_bytes: raw.len() as u64,
            uncompressed_sha256: uncomp_sha,
        }
    }

    #[test]
    fn manifest_validation_rejects_stale_schema_and_path_traversal() {
        let good = PrebuiltManifest {
            schema_version: 1,
            api_level: 33,
            initrd_schema_version: INITRD_SCHEMA_VERSION,
            files: vec![
                PrebuiltFile {
                    role: PrebuiltRole::System,
                    filename: "system.efs".into(),
                    url: "system.efs.zst".into(),
                    parts: Vec::new(),
                    compression: PrebuiltCompression::Zstd,
                    compressed_bytes: 10,
                    compressed_sha256: "a".repeat(64),
                    uncompressed_bytes: 20,
                    uncompressed_sha256: "b".repeat(64),
                },
                PrebuiltFile {
                    role: PrebuiltRole::Initrd,
                    filename: "initrd-gki61.img".into(),
                    url: "initrd-gki61.img".into(),
                    parts: Vec::new(),
                    compression: PrebuiltCompression::None,
                    compressed_bytes: 10,
                    compressed_sha256: "c".repeat(64),
                    uncompressed_bytes: 10,
                    uncompressed_sha256: "c".repeat(64),
                },
                PrebuiltFile {
                    role: PrebuiltRole::Bridge,
                    filename: TETO_OVERLAY_FILENAME.into(),
                    url: "teto-overlay.img.zst".into(),
                    parts: Vec::new(),
                    compression: PrebuiltCompression::Zstd,
                    compressed_bytes: 10,
                    compressed_sha256: "d".repeat(64),
                    uncompressed_bytes: 20,
                    uncompressed_sha256: "e".repeat(64),
                },
                PrebuiltFile {
                    role: PrebuiltRole::Kernel,
                    filename: QEMUPLAY_KERNEL_FILENAME.into(),
                    url: QEMUPLAY_KERNEL_FILENAME.into(),
                    parts: Vec::new(),
                    compression: PrebuiltCompression::None,
                    compressed_bytes: 10,
                    compressed_sha256: "f".repeat(64),
                    uncompressed_bytes: 10,
                    uncompressed_sha256: "f".repeat(64),
                },
            ],
        };
        assert!(good.validate(33).is_ok());
        assert!(good.validate(37).is_err());

        let mut stale = good.clone();
        stale.initrd_schema_version = INITRD_SCHEMA_VERSION.saturating_sub(1);
        assert!(stale.validate(33).is_err());

        let mut traversal = good.clone();
        traversal.files[0].filename = "../evil.efs".into();
        assert!(traversal.validate(33).is_err());
    }

    #[test]
    fn local_prebuilt_bundle_roundtrip_provisions_a17_and_rejects_corruption() {
        let tmp = tempdir().unwrap();
        let bundle_dir = tmp.path().join("bundle");
        fs::create_dir_all(&bundle_dir).unwrap();

        let mut files = vec![
            make_entry(
                &bundle_dir,
                PrebuiltRole::System,
                "system_a17.efs",
                b"fake-system-erofs-payload-a17-split-across-two-chunks",
                true,
            ),
            make_entry(
                &bundle_dir,
                PrebuiltRole::Initrd,
                "initrd-a17-gki612.img",
                b"fake-initrd-a17-payload",
                false,
            ),
            make_entry(
                &bundle_dir,
                PrebuiltRole::Bridge,
                "a17-dual-bridge.img",
                b"fake-bridge-ext4-payload",
                true,
            ),
            make_entry(
                &bundle_dir,
                PrebuiltRole::Gapps,
                "a17-gapps.img",
                b"fake-gapps-ext4-payload",
                true,
            ),
            make_entry(
                &bundle_dir,
                PrebuiltRole::Kernel,
                QEMUPLAY_A17_KERNEL_FILENAME,
                b"fake-kernel-6.12-bzImage",
                false,
            ),
        ];
        // Split system_a17.efs.zst into 2 chunks to exercise multi-part GitHub Releases support.
        let sys_zst = fs::read(bundle_dir.join("system_a17.efs.zst")).unwrap();
        let mid = sys_zst.len() / 2;
        fs::write(bundle_dir.join("system_a17.efs.zst.part00"), &sys_zst[..mid]).unwrap();
        fs::write(bundle_dir.join("system_a17.efs.zst.part01"), &sys_zst[mid..]).unwrap();
        fs::remove_file(bundle_dir.join("system_a17.efs.zst")).unwrap();
        files[0].parts = vec![
            "system_a17.efs.zst.part00".into(),
            "system_a17.efs.zst.part01".into(),
        ];

        let manifest = PrebuiltManifest {
            schema_version: PREBUILT_MANIFEST_SCHEMA_VERSION,
            api_level: 37,
            initrd_schema_version: INITRD_A17_SCHEMA_VERSION,
            files,
        };
        let manifest_path = bundle_dir.join("manifest-a17.json");
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).unwrap()).unwrap();

        let cache = tmp.path().join("cache");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            cache,
            tmp.path().join("run"),
        );
        let source = ManifestSource::LocalFile(manifest_path.clone());
        let mut stages = Vec::new();
        install_manifest(&paths, 37, &manifest, &source, &mut |p| {
            stages.push(p.stage);
        })
        .expect("prebuilt A17 install must succeed");

        assert!(a17_runtime_ready(&paths), "a17_runtime_ready must be true after prebuilt install");
        assert_eq!(
            fs::read(paths.a17_system()).unwrap(),
            b"fake-system-erofs-payload-a17-split-across-two-chunks"
        );
        assert_eq!(
            fs::read(paths.kernels_dir().join(QEMUPLAY_A17_KERNEL_FILENAME)).unwrap(),
            b"fake-kernel-6.12-bzImage"
        );
        assert!(stages.contains(&ProvisionStage::Downloading));

        // Corrupt a compressed archive and confirm verification rejects it cleanly.
        fs::write(bundle_dir.join("a17-gapps.img.zst"), b"corrupted").unwrap();
        let err = install_manifest(&paths, 37, &manifest, &source, &mut |_| {}).unwrap_err();
        assert!(matches!(
            err,
            QemuError::SizeMismatch { .. } | QemuError::ChecksumMismatch { .. }
        ));
    }
}
