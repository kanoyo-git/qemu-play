//! Shared host<->guest media transfer manager with MediaStore scan notifications.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use crate::adb::AdbClient;
use crate::{GuestError, GuestResult};

const MEDIA_TRANSFER_TIMEOUT: Duration = Duration::from_secs(120);
const MEDIA_SCAN_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Other,
}

impl MediaKind {
    pub fn from_path(path: &Path) -> Self {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(|s| s.to_ascii_lowercase());
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "avif") => Self::Image,
            Some("mp4" | "m4v" | "mkv" | "mov" | "avi" | "wmv" | "webm" | "3gp" | "ts" | "mts") => {
                Self::Video
            }
            Some("mp3" | "wav" | "ogg" | "flac" | "m4a" | "aac") => Self::Audio,
            _ => Self::Other,
        }
    }

    pub fn guest_directory(self) -> &'static str {
        match self {
            Self::Image => "/sdcard/Pictures",
            Self::Video => "/sdcard/Movies",
            Self::Audio | Self::Other => "/sdcard/Download",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaItem {
    pub name: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub modified_epoch_s: i64,
    pub kind: MediaKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResult {
    pub staged_host_path: PathBuf,
    pub guest_path: String,
    pub kind: MediaKind,
}

/// Lists regular files directly inside the host shared/media folder, newest first.
pub fn list_shared_media(dir: &Path) -> GuestResult<Vec<MediaItem>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    for entry in WalkDir::new(dir).max_depth(1).min_depth(1) {
        let entry = match entry {
            Ok(e) => e,
            Err(err) => {
                tracing::debug!(?err, dir = %dir.display(), "skipping unreadable media entry");
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let path = entry.path().to_path_buf();
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(err) => {
                tracing::debug!(?err, path = %path.display(), "skipping media item without metadata");
                continue;
            }
        };
        let modified_epoch_s = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs().min(i64::MAX as u64) as i64)
            .unwrap_or(0);
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        items.push(MediaItem {
            name,
            kind: MediaKind::from_path(&path),
            size_bytes: meta.len(),
            modified_epoch_s,
            path,
        });
    }

    items.sort_by(|a, b| {
        b.modified_epoch_s
            .cmp(&a.modified_epoch_s)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    Ok(items)
}

/// Copies a host file into `shared_dir`, pushes it to Android's media directory, and triggers
/// `MEDIA_SCANNER_SCAN_FILE` so Gallery and apps see it immediately.
pub fn import_host_file(
    adb: &AdbClient,
    shared_dir: &Path,
    source_path: &Path,
) -> GuestResult<ImportResult> {
    let meta = fs::metadata(source_path).map_err(|source| GuestError::io_path(source_path, source))?;
    if !meta.is_file() {
        return Err(GuestError::InvalidPath {
            path: source_path.to_path_buf(),
            reason: "source is not a regular file".to_string(),
        });
    }
    let filename = source_path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty() && !s.contains('\0'))
        .ok_or_else(|| GuestError::InvalidPath {
            path: source_path.to_path_buf(),
            reason: "invalid filename".to_string(),
        })?;

    fs::create_dir_all(shared_dir).map_err(|source| GuestError::io_path(shared_dir, source))?;
    let staged_host_path = resolve_unique_path(shared_dir, filename);
    fs::copy(source_path, &staged_host_path)
        .map_err(|source| GuestError::io_path(&staged_host_path, source))?;
    clear_readonly_flag(&staged_host_path);

    let staged_name = staged_host_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(filename);
    let kind = MediaKind::from_path(&staged_host_path);
    let guest_dir = kind.guest_directory();
    let guest_path = format!("{guest_dir}/{staged_name}");

    adb.shell_timeout(&["mkdir", "-p", guest_dir], MEDIA_SCAN_TIMEOUT)?;
    adb.push(&staged_host_path, &guest_path, MEDIA_TRANSFER_TIMEOUT)?;

    let scan_cmd = build_media_scan_command(&guest_path);
    let scan_refs: Vec<&str> = scan_cmd.iter().map(String::as_str).collect();
    if let Err(err) = adb.shell_timeout(&scan_refs, MEDIA_SCAN_TIMEOUT) {
        tracing::warn!(?err, guest_path, "media scanner broadcast failed");
    }

    Ok(ImportResult {
        staged_host_path,
        guest_path,
        kind,
    })
}

/// Pulls a guest media file into a host folder.
pub fn export_guest_file(
    adb: &AdbClient,
    remote_path: &str,
    dest_dir: &Path,
    overwrite: bool,
) -> GuestResult<PathBuf> {
    if !remote_path.starts_with('/') || remote_path.contains("..") || remote_path.contains('\0') {
        return Err(GuestError::InvalidPath {
            path: PathBuf::from(remote_path),
            reason: "remote media path must be absolute without parent traversal".to_string(),
        });
    }
    let filename = Path::new(remote_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| GuestError::InvalidPath {
            path: PathBuf::from(remote_path),
            reason: "remote media path lacks filename".to_string(),
        })?;

    fs::create_dir_all(dest_dir).map_err(|source| GuestError::io_path(dest_dir, source))?;
    let dest_path = if overwrite {
        dest_dir.join(filename)
    } else {
        resolve_unique_path(dest_dir, filename)
    };
    adb.pull(remote_path, &dest_path, MEDIA_TRANSFER_TIMEOUT)?;
    Ok(dest_path)
}

pub fn delete_media_file(path: &Path) -> GuestResult<()> {
    fs::remove_file(path).map_err(|source| GuestError::io_path(path, source))
}

/// Ensures `dir` exists and opens it with the desktop's default file manager.
pub fn open_media_folder(dir: &Path) -> GuestResult<()> {
    fs::create_dir_all(dir).map_err(|source| GuestError::io_path(dir, source))?;
    open::that(dir).map_err(|source| GuestError::io_path(dir, source))
}

/// Builds the Android `am broadcast` argument array for indexing a newly written media file.
pub fn build_media_scan_command(guest_path: &str) -> Vec<String> {
    vec![
        "am".to_string(),
        "broadcast".to_string(),
        "-a".to_string(),
        "android.intent.action.MEDIA_SCANNER_SCAN_FILE".to_string(),
        "-d".to_string(),
        format!("file://{guest_path}"),
    ]
}

pub(crate) fn resolve_unique_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(filename);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    let ext = path.extension().and_then(|e| e.to_str());

    for index in 1..10_000u32 {
        let name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem}_{index}.{ext}"),
            _ => format!("{stem}_{index}"),
        };
        let next = dir.join(name);
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}_{}", chrono::Utc::now().timestamp_millis()))
}

fn clear_readonly_flag(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                perms.set_mode(perms.mode() | 0o200);
            }
            if let Err(err) = fs::set_permissions(path, perms) {
                tracing::debug!(?err, path = %path.display(), "could not clear readonly flag");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_and_classifies_media_items() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("shot.png"), b"png").expect("write png");
        fs::write(tmp.path().join("clip.MP4"), b"mp4").expect("write mp4");
        fs::write(tmp.path().join("notes.txt"), b"txt").expect("write txt");

        let items = list_shared_media(tmp.path()).expect("list media");
        assert_eq!(items.len(), 3);
        let find = |name: &str| items.iter().find(|i| i.name == name).expect("item").kind;
        assert_eq!(find("shot.png"), MediaKind::Image);
        assert_eq!(find("clip.MP4"), MediaKind::Video);
        assert_eq!(find("notes.txt"), MediaKind::Other);
        assert_eq!(MediaKind::Image.guest_directory(), "/sdcard/Pictures");
        assert_eq!(MediaKind::Video.guest_directory(), "/sdcard/Movies");
        assert_eq!(MediaKind::Other.guest_directory(), "/sdcard/Download");
    }

    #[test]
    fn unique_path_appends_numeric_suffix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        fs::write(tmp.path().join("frame.png"), b"1").expect("seed");
        let next = resolve_unique_path(tmp.path(), "frame.png");
        assert_eq!(next, tmp.path().join("frame_1.png"));
    }

    #[test]
    fn media_scan_command_uses_file_uri() {
        let cmd = build_media_scan_command("/sdcard/Pictures/my shot.png");
        assert_eq!(cmd[0], "am");
        assert_eq!(cmd[3], "android.intent.action.MEDIA_SCANNER_SCAN_FILE");
        assert_eq!(cmd[5], "file:///sdcard/Pictures/my shot.png");
    }
}
