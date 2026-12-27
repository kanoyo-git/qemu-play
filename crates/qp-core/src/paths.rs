use std::fs;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::models::InstanceId;

const APP_DIR_NAME: &str = "qemuplay";
const MEDIA_DIR_NAME: &str = "QemuPlay";

#[derive(Debug, Error)]
pub enum PathError {
    #[error("unable to resolve XDG directory: {0}")]
    MissingBaseDir(&'static str),
    #[error("failed to create directory {path}: {source}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    pub runtime_dir: PathBuf,
    pub pictures_dir: PathBuf,
    pub documents_dir: PathBuf,
}

impl AppPaths {
    pub fn from_xdg() -> Result<Self, PathError> {
        let config_base = dirs::config_dir().ok_or(PathError::MissingBaseDir("XDG_CONFIG_HOME"))?;
        let data_base =
            dirs::data_local_dir().ok_or(PathError::MissingBaseDir("XDG_DATA_HOME"))?;
        let cache_base = dirs::cache_dir().ok_or(PathError::MissingBaseDir("XDG_CACHE_HOME"))?;
        let runtime_dir = dirs::runtime_dir()
            .map(|d| d.join(APP_DIR_NAME))
            .unwrap_or_else(|| cache_base.join(APP_DIR_NAME).join("run"));
        let pictures_dir = dirs::picture_dir()
            .map(|d| d.join(MEDIA_DIR_NAME))
            .unwrap_or_else(|| data_base.join(APP_DIR_NAME).join("media"));
        let documents_dir = dirs::document_dir()
            .unwrap_or_else(|| data_base.join(APP_DIR_NAME).join("documents"));

        Ok(Self {
            config_dir: config_base.join(APP_DIR_NAME),
            data_dir: data_base.join(APP_DIR_NAME),
            cache_dir: cache_base.join(APP_DIR_NAME),
            runtime_dir,
            pictures_dir,
            documents_dir,
        })
    }

    pub fn with_base(
        config_dir: impl Into<PathBuf>,
        data_dir: impl Into<PathBuf>,
        cache_dir: impl Into<PathBuf>,
        runtime_dir: impl Into<PathBuf>,
    ) -> Self {
        let data = data_dir.into();
        Self {
            config_dir: config_dir.into(),
            pictures_dir: data.join("media"),
            documents_dir: data.join("documents"),
            data_dir: data,
            cache_dir: cache_dir.into(),
            runtime_dir: runtime_dir.into(),
        }
    }

    // Config files
    pub fn settings_file(&self) -> PathBuf {
        self.config_dir.join("settings.toml")
    }

    pub fn shortcuts_file(&self) -> PathBuf {
        self.config_dir.join("shortcuts.json")
    }

    pub fn locations_file(&self) -> PathBuf {
        self.config_dir.join("locations.json")
    }

    pub fn device_profiles_file(&self) -> PathBuf {
        self.config_dir.join("device_profiles.json")
    }

    pub fn instances_config_dir(&self) -> PathBuf {
        self.config_dir.join("instances")
    }

    pub fn instance_config_dir(&self, id: &InstanceId) -> PathBuf {
        self.instances_config_dir().join(id.as_str())
    }

    pub fn instance_config_file(&self, id: &InstanceId) -> PathBuf {
        self.instance_config_dir(id).join("instance.toml")
    }

    pub fn apps_config_dir(&self) -> PathBuf {
        self.config_dir.join("apps")
    }

    pub fn app_config_file(&self, package_id: &str) -> PathBuf {
        self.apps_config_dir()
            .join(format!("{}.toml", sanitize_filename(package_id)))
    }

    pub fn instance_app_config_file(&self, id: &InstanceId, package_id: &str) -> PathBuf {
        self.instance_config_dir(id)
            .join("apps")
            .join(format!("{}.toml", sanitize_filename(package_id)))
    }

    pub fn keymaps_dir(&self) -> PathBuf {
        self.config_dir.join("keymaps")
    }

    pub fn package_keymaps_dir(&self, package_id: &str) -> PathBuf {
        self.keymaps_dir().join(sanitize_filename(package_id))
    }

    pub fn macros_dir(&self) -> PathBuf {
        self.config_dir.join("macros")
    }

    // Data files
    pub fn instances_data_dir(&self) -> PathBuf {
        self.data_dir.join("instances")
    }

    pub fn instance_data_dir(&self, id: &InstanceId) -> PathBuf {
        self.instances_data_dir().join(id.as_str())
    }

    pub fn instance_userdata_file(&self, id: &InstanceId) -> PathBuf {
        self.instance_data_dir(id).join("userdata.ext4")
    }

    pub fn instance_shared_dir(&self, id: &InstanceId) -> PathBuf {
        self.instance_data_dir(id).join("shared")
    }

    pub fn media_dir(&self) -> PathBuf {
        self.data_dir.join("media")
    }

    pub fn screenshots_dir(&self) -> PathBuf {
        self.media_dir().join("screenshots")
    }

    pub fn recordings_dir(&self) -> PathBuf {
        self.media_dir().join("recordings")
    }

    pub fn icons_dir(&self) -> PathBuf {
        self.data_dir.join("icons")
    }

    pub fn app_icon_file(&self, package_id: &str) -> PathBuf {
        self.icons_dir()
            .join(format!("{}.png", sanitize_filename(package_id)))
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    // Cache files
    pub fn images_dir(&self) -> PathBuf {
        self.cache_dir.join("images")
    }

    pub fn kernels_dir(&self) -> PathBuf {
        self.cache_dir.join("kernels")
    }

    pub fn runtime_cache_dir(&self) -> PathBuf {
        self.cache_dir.join("runtime")
    }

    pub fn a17_system(&self) -> PathBuf {
        self.runtime_cache_dir().join("system_a17.efs")
    }

    pub fn a17_base_initrd(&self) -> PathBuf {
        self.runtime_cache_dir().join("initrd-a17-base.img")
    }

    pub fn a17_initrd(&self) -> PathBuf {
        self.runtime_cache_dir().join("initrd-a17-gki612.img")
    }

    pub fn a17_bridge(&self) -> PathBuf {
        self.runtime_cache_dir().join("a17-dual-bridge.img")
    }

    pub fn a17_gapps(&self) -> PathBuf {
        self.runtime_cache_dir().join("a17-gapps.img")
    }

    pub fn a17_kernel(&self) -> PathBuf {
        self.kernels_dir()
            .join("gki-android16-6.12-17292244-bzImage")
    }

    pub fn a17_modules(&self) -> PathBuf {
        self.kernels_dir()
            .join("gki-android16-6.12-17292244-initramfs.img")
    }

    // Runtime files
    pub fn instance_runtime_dir(&self, id: &InstanceId) -> PathBuf {
        self.runtime_dir.join(id.as_str())
    }

    pub fn qmp_sock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("qmp.sock")
    }

    pub fn sync_sock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("sync.sock")
    }

    pub fn serial_log(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("serial.log")
    }

    pub fn serial_sock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("serial.sock")
    }

    pub fn ctrl_sock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("ctrl.sock")
    }

    pub fn xfer_sock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("xfer.sock")
    }

    pub fn audio_profile_file(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("audio_profile")
    }

    pub fn qemu_stderr_log(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("qemu.stderr.log")
    }

    pub fn instance_lock(&self, id: &InstanceId) -> PathBuf {
        self.instance_runtime_dir(id).join("instance.lock")
    }

    pub fn compaction_lock(&self) -> PathBuf {
        self.runtime_dir.join("compaction.lock")
    }

    pub fn ensure_dirs(&self) -> Result<(), PathError> {
        let required = [
            self.config_dir.clone(),
            self.instances_config_dir(),
            self.apps_config_dir(),
            self.keymaps_dir(),
            self.macros_dir(),
            self.data_dir.clone(),
            self.instances_data_dir(),
            self.media_dir(),
            self.screenshots_dir(),
            self.recordings_dir(),
            self.icons_dir(),
            self.logs_dir(),
            self.backups_dir(),
            self.cache_dir.clone(),
            self.images_dir(),
            self.kernels_dir(),
            self.runtime_cache_dir(),
            self.runtime_dir.clone(),
        ];

        for dir in required {
            create_dir_if_missing(&dir)?;
        }
        Ok(())
    }

    pub fn ensure_instance_dirs(&self, id: &InstanceId) -> Result<(), PathError> {
        let required = [
            self.instance_config_dir(id),
            self.instance_config_dir(id).join("apps"),
            self.instance_data_dir(id),
            self.instance_shared_dir(id),
            self.instance_runtime_dir(id),
        ];

        for dir in required {
            create_dir_if_missing(&dir)?;
        }
        Ok(())
    }
}

fn create_dir_if_missing(path: &Path) -> Result<(), PathError> {
    fs::create_dir_all(path).map_err(|source| PathError::CreateDir {
        path: path.to_path_buf(),
        source,
    })
}

pub fn sanitize_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('.');
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn ensure_dirs_creates_full_xdg_tree() {
        let tmp = tempdir().expect("tempdir");
        let paths = AppPaths::with_base(
            tmp.path().join("cfg"),
            tmp.path().join("data"),
            tmp.path().join("cache"),
            tmp.path().join("run"),
        );

        paths.ensure_dirs().expect("ensure_dirs");
        let id = InstanceId::new("default").expect("valid id");
        paths.ensure_instance_dirs(&id).expect("ensure_instance_dirs");

        assert!(paths.macros_dir().is_dir());
        assert!(paths.keymaps_dir().is_dir());
        assert!(paths.images_dir().is_dir());
        assert!(paths.kernels_dir().is_dir());
        assert!(paths.runtime_cache_dir().is_dir());
        assert!(paths.instance_shared_dir(&id).is_dir());
        assert!(paths.instance_runtime_dir(&id).is_dir());
        assert_eq!(
            paths.qmp_sock(&id),
            tmp.path().join("run/default/qmp.sock")
        );
    }

    #[test]
    fn sanitize_filename_strips_traversal_and_special_chars() {
        assert_eq!(sanitize_filename("../foo/bar:baz"), "_foo_bar_baz");
        assert_eq!(sanitize_filename("com.example.game"), "com.example.game");
        assert_eq!(sanitize_filename("..."), "unnamed");
    }
}
