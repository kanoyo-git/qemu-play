use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;
use thiserror::Error;

use crate::models::{
    AbiMode, AndroidVersion, AstcMode, AudioProfile, CpuPreset, EcoModeState, ExitBehavior, InstanceId,
    ManagerPreferences, NativeBridgeMode, NativeGamepadMode, NotificationMute, OrientationMode,
    QualityTier, RamPreset, RendererMode, ResolutionTier, ScreenshotFormat, ThemeKind,
    WindowGeometry,
};

pub const MIN_RAM_MB: u32 = 600;
pub const MIN_RESOLUTION: u32 = 480;
pub const MAX_STANDARD_RESOLUTION: u32 = 3840;
pub const MIN_FPS: u32 = 1;
pub const MAX_STANDARD_FPS: u32 = 60;
pub const MAX_HIGH_FPS: u32 = 240;
pub const MAX_ULTRA_HIGH_FPS: u32 = 1000;
pub const MIN_PORT: u16 = 1024;
pub const MIN_DPI: u32 = 120;
pub const MAX_DPI: u32 = 640;
pub const VALID_DPIS: [u32; 6] = [160, 240, 320, 395, 500, 525];
pub const DEFAULT_HOSTMEM_GB: u32 = 4;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Android 17 does not support 32-bit ARM applications")]
    UnsupportedArm32,
    #[error("I/O error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML at {path}: {source}")]
    TomlParse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("failed to serialize TOML: {0}")]
    TomlSerialize(#[from] toml::ser::Error),
    #[error("failed to parse JSON at {path}: {source}")]
    JsonParse {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("failed to serialize JSON: {0}")]
    JsonSerialize(#[from] serde_json::Error),
    #[error("vCPU count {value} out of allowed range 1..={max}")]
    InvalidVcpu { value: u32, max: u32 },
    #[error("RAM {value} MB out of allowed range {min}..={max} MB")]
    InvalidRam { value: u32, min: u32, max: u32 },
    #[error("resolution {axis} {value}px out of allowed range {min}..={max}px")]
    InvalidResolution {
        axis: &'static str,
        value: u32,
        min: u32,
        max: u32,
    },
    #[error("FPS cap {value} out of allowed range {min}..={max}")]
    InvalidFps { value: u32, min: u32, max: u32 },
    #[error("DPI {value} out of allowed range {MIN_DPI}..={MAX_DPI}")]
    InvalidDpi { value: u32 },
    #[error("hostmem {value} GB out of allowed range 1..=16 GB")]
    InvalidHostmem { value: u32 },
    #[error("port {value} out of allowed range {min}..=65535")]
    InvalidPort { value: u16, min: u16 },
    #[error("UI scale {value} out of allowed range 0.75..=2.0")]
    InvalidUiScale { value: f32 },
    #[error("shortcut '{combo}' is reserved by the system")]
    ReservedShortcut { combo: String },
    #[error("invalid shortcut '{combo}': {reason}")]
    InvalidShortcut { combo: String, reason: String },
    #[error("shortcut '{combo}' conflicts with '{existing}'")]
    ShortcutConflict { combo: String, existing: String },
    #[error("instances per row must be at least 1")]
    InvalidInstancesPerRow,
    #[error("batch start interval {value}s out of allowed range 0..=99")]
    InvalidBatchInterval { value: u32 },
    #[error("mutually exclusive orientation overrides enabled for app")]
    ConflictingAppOrientation,
    #[error("mouse sensitivity {value} out of allowed range 0.0..=10.0")]
    InvalidSensitivity { value: f32 },
    #[error("unknown device profile preset '{0}'")]
    UnknownDeviceProfile(String),
}

// Atomic persistence helpers

pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| ConfigError::Io {
        path: parent.to_path_buf(),
        source,
    })?;

    if path.exists() {
        let bak_name = path
            .file_name()
            .map(|n| format!("{}.bak", n.to_string_lossy()))
            .unwrap_or_else(|| "config.bak".to_string());
        let bak_path = parent.join(bak_name);
        if let Err(err) = fs::copy(path, &bak_path) {
            tracing::warn!(?err, path = %bak_path.display(), "failed to update backup file");
        }
    }

    let mut tmp = NamedTempFile::new_in(parent).map_err(|source| ConfigError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    tmp.write_all(bytes).map_err(|source| ConfigError::Io {
        path: tmp.path().to_path_buf(),
        source,
    })?;
    tmp.as_file().sync_all().map_err(|source| ConfigError::Io {
        path: tmp.path().to_path_buf(),
        source,
    })?;
    tmp.persist(path).map_err(|err| ConfigError::Io {
        path: path.to_path_buf(),
        source: err.error,
    })?;

    if let Ok(dir) = File::open(parent) {
        if let Err(err) = dir.sync_all() {
            tracing::debug!(?err, path = %parent.display(), "directory sync skipped");
        }
    }
    Ok(())
}

pub fn save_toml<T: Serialize>(path: &Path, value: &T) -> Result<(), ConfigError> {
    let content = toml::to_string_pretty(value)?;
    write_atomic(path, content.as_bytes())
}

pub fn load_toml<T: DeserializeOwned>(path: &Path) -> Result<T, ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&content).map_err(|source| ConfigError::TomlParse {
        path: path.to_path_buf(),
        source,
    })
}

pub fn save_json<T: Serialize>(path: &Path, value: &T) -> Result<(), ConfigError> {
    let content = serde_json::to_string_pretty(value)?;
    write_atomic(path, content.as_bytes())
}

pub fn load_json<T: DeserializeOwned>(path: &Path) -> Result<T, ConfigError> {
    let content = fs::read_to_string(path).map_err(|source| ConfigError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    serde_json::from_str(&content).map_err(|source| ConfigError::JsonParse {
        path: path.to_path_buf(),
        source,
    })
}

// Tier 1: Global Settings

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotificationPreferences {
    pub background_mode_enabled: bool,
    pub sounds_enabled: bool,
    pub toasts_enabled: bool,
}

impl Default for NotificationPreferences {
    fn default() -> Self {
        Self {
            background_mode_enabled: false,
            sounds_enabled: true,
            toasts_enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerPortConfig {
    pub agent_port: u16,
    pub client_port: u16,
    pub player_port: u16,
    pub manager_port: u16,
    pub sensor_udp_port: u16,
}

impl Default for ServerPortConfig {
    fn default() -> Self {
        Self {
            agent_port: 2861,
            client_port: 2871,
            player_port: 2881,
            manager_port: 2961,
            sensor_udp_port: 2921,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GlobalSettings {
    pub locale: String,
    pub theme: ThemeKind,
    pub wallpaper_path: Option<PathBuf>,
    pub start_on_android_home: bool,
    pub trim_memory_enabled: bool,
    pub trim_threshold_mb: u32,
    pub trim_interval_ms: u64,
    pub prefer_dedicated_gpu: bool,
    pub cursor_custom_enabled: bool,
    pub gamepad_detection_enabled: bool,
    pub gamepad_vibration_enabled: bool,
    pub rich_presence_enabled: bool,
    pub add_desktop_shortcuts: bool,
    pub close_action: ExitBehavior,
    pub confirm_on_close: bool,
    pub escape_exits_fullscreen: bool,
    pub boss_key: String,
    pub media_folder_path: Option<PathBuf>,
    pub screenshot_folder_prompt_pending: bool,
    pub screenshot_format: ScreenshotFormat,
    pub screenshot_jpeg_quality: u8,
    pub include_overlays_in_screenshot: bool,
    pub shutter_sound_enabled: bool,
    pub clipboard_sync_enabled: bool,
    pub ui_scale: f32,
    pub first_run_completed: bool,
    pub notifications: NotificationPreferences,
    pub eco_mode: EcoModeState,
    pub manager: ManagerPreferences,
    pub server_ports: ServerPortConfig,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            locale: "en-US".to_string(),
            theme: ThemeKind::Dark,
            wallpaper_path: None,
            start_on_android_home: false,
            trim_memory_enabled: false,
            trim_threshold_mb: 700,
            trim_interval_ms: 60_000,
            prefer_dedicated_gpu: true,
            cursor_custom_enabled: true,
            gamepad_detection_enabled: true,
            gamepad_vibration_enabled: false,
            rich_presence_enabled: false,
            add_desktop_shortcuts: true,
            close_action: ExitBehavior::CloseCurrent,
            confirm_on_close: true,
            escape_exits_fullscreen: false,
            boss_key: String::new(),
            media_folder_path: None,
            screenshot_folder_prompt_pending: true,
            screenshot_format: ScreenshotFormat::Png,
            screenshot_jpeg_quality: 90,
            include_overlays_in_screenshot: false,
            shutter_sound_enabled: true,
            clipboard_sync_enabled: true,
            ui_scale: 1.0,
            first_run_completed: false,
            notifications: NotificationPreferences::default(),
            eco_mode: EcoModeState::default(),
            manager: ManagerPreferences::default(),
            server_ports: ServerPortConfig::default(),
        }
    }
}

// Tier 2: Per-Instance Settings

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DisplaySettings {
    pub orientation: OrientationMode,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub stretch_fullscreen: bool,
}

impl Default for DisplaySettings {
    fn default() -> Self {
        Self {
            orientation: OrientationMode::Landscape,
            width: 1600,
            height: 900,
            dpi: 160,
            stretch_fullscreen: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GraphicsSettings {
    pub renderer_api: RendererMode,
    pub prefer_dedicated_gpu: bool,
    pub astc_mode: AstcMode,
    pub astc_hw_supported: bool,
    pub max_hostmem_gb: u32,
}

impl Default for GraphicsSettings {
    fn default() -> Self {
        Self {
            renderer_api: RendererMode::VirGl,
            prefer_dedicated_gpu: true,
            astc_mode: AstcMode::SoftwareCache,
            astc_hw_supported: false,
            max_hostmem_gb: DEFAULT_HOSTMEM_GB,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSettings {
    pub muted: bool,
    pub volume: u8,
    pub output_device: String,
    pub input_device: String,
    pub profile: AudioProfile,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            muted: false,
            volume: 80,
            output_device: "default".to_string(),
            input_device: "disabled".to_string(),
            profile: AudioProfile::Standard,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadInstanceSettings {
    pub native_mode: NativeGamepadMode,
}

impl Default for GamepadInstanceSettings {
    fn default() -> Self {
        Self {
            native_mode: NativeGamepadMode::Auto,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DialogPreferences {
    pub warn_delete_macro: bool,
    pub warn_delete_scheme: bool,
    pub show_minimize_popup_on_close: bool,
    pub show_controls_onboarding: bool,
    pub show_shooting_mode_hint: bool,
}

impl Default for DialogPreferences {
    fn default() -> Self {
        Self {
            warn_delete_macro: true,
            warn_delete_scheme: true,
            show_minimize_popup_on_close: true,
            show_controls_onboarding: true,
            show_shooting_mode_hint: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DeviceProfileMode {
    #[default]
    Preset,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SelectedDeviceProfile {
    pub mode: DeviceProfileMode,
    pub preset_id: String,
    pub manufacturer: String,
    pub brand: String,
    pub model: String,
    pub carrier_code: String,
}

impl Default for SelectedDeviceProfile {
    fn default() -> Self {
        Self {
            mode: DeviceProfileMode::Preset,
            preset_id: "rog_phone_5_a13".to_string(),
            manufacturer: "asus".to_string(),
            brand: "asus".to_string(),
            model: "ASUS_I005DA".to_string(),
            carrier_code: "310260".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdbSettings {
    pub enabled: bool,
    pub ephemeral_until_restart: bool,
    pub host_port: u16,
}

impl Default for AdbSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            ephemeral_until_restart: false,
            host_port: 5555,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct InstanceSettings {
    pub instance_id: InstanceId,
    pub display_name: String,
    pub is_default: bool,
    pub android_api_level: u32,
    pub cpu_preset: CpuPreset,
    pub vcpu_count: u32,
    pub ram_preset: RamPreset,
    pub ram_mb: u32,
    pub fps_cap: u32,
    pub high_fps_enabled: bool,
    pub ultra_high_fps_enabled: bool,
    pub show_fps_overlay: bool,
    pub vsync_enabled: bool,
    pub hide_hypervisor: bool,
    pub abi_mode: AbiMode,
    pub native_bridge: NativeBridgeMode,
    #[serde(default = "default_per_app_native_bridge")]
    pub per_app_native_bridge: BTreeMap<String, NativeBridgeMode>,
    pub shared_folders_enabled: bool,
    pub input_debug_show_taps: bool,
    pub input_debug_pointer_location: bool,
    pub pin_to_top: bool,
    pub overlay_visible: bool,
    pub overlay_opacity: f32,
    pub game_controls_enabled: bool,
    pub display: DisplaySettings,
    pub graphics: GraphicsSettings,
    pub audio: AudioSettings,
    pub gamepad: GamepadInstanceSettings,
    pub dialogs: DialogPreferences,
    pub device_profile: SelectedDeviceProfile,
    pub persistent_mac: Option<String>,
    pub device_serial: Option<String>,
    pub adb: AdbSettings,
    pub guest_rpc_host_port: u16,
    pub window_geometry: Option<WindowGeometry>,
    pub saved_location: Option<(f64, f64)>,
    pub first_boot_completed: bool,
}

impl Default for InstanceSettings {
    fn default() -> Self {
        Self {
            instance_id: InstanceId::default_instance(),
            display_name: "Instance 1".to_string(),
            is_default: true,
            android_api_level: 33,
            cpu_preset: CpuPreset::High,
            vcpu_count: 4,
            ram_preset: RamPreset::High,
            ram_mb: 4096,
            fps_cap: 240,
            high_fps_enabled: true,
            ultra_high_fps_enabled: false,
            show_fps_overlay: true,
            vsync_enabled: false,
            hide_hypervisor: false,
            abi_mode: AbiMode::Auto64,
            native_bridge: NativeBridgeMode::default(),
            per_app_native_bridge: default_per_app_native_bridge(),
            shared_folders_enabled: true,
            input_debug_show_taps: false,
            input_debug_pointer_location: false,
            pin_to_top: false,
            overlay_visible: true,
            overlay_opacity: 0.65,
            game_controls_enabled: true,
            display: DisplaySettings::default(),
            graphics: GraphicsSettings::default(),
            audio: AudioSettings::default(),
            gamepad: GamepadInstanceSettings::default(),
            dialogs: DialogPreferences::default(),
            device_profile: SelectedDeviceProfile::default(),
            persistent_mac: None,
            device_serial: None,
            adb: AdbSettings::default(),
            guest_rpc_host_port: 9999,
            window_geometry: None,
            saved_location: None,
            first_boot_completed: false,
        }
    }
}

impl InstanceSettings {
    pub fn android_version(&self) -> AndroidVersion {
        AndroidVersion::from_api_level(self.android_api_level)
    }

    /// Apply OS defaults only at creation time. Never reset per-game choices on load.
    pub fn for_android_version(mut self, version: AndroidVersion, hardware_gpu: bool) -> Self {
        self.android_api_level = version.api_level();
        self.abi_mode = AbiMode::Auto64;
        self.graphics.renderer_api = if hardware_gpu {
            version.default_renderer()
        } else {
            RendererMode::Software
        };
        self.apply_device_profile_preset(
            &DeviceProfileCatalog::presets_for(self.android_api_level)[0],
        );
        self.native_bridge = NativeBridgeMode::Teto;
        self.per_app_native_bridge = default_per_app_native_bridge();
        self
    }

    pub fn resolved_preset(&self) -> &'static DeviceProfilePreset {
        DeviceProfileCatalog::resolve_for(self.android_api_level, &self.device_profile.preset_id)
    }

    /// Selects gamer-ready CPU/RAM defaults tuned to the host hardware without starving the host.
    pub fn recommended_for_host(host_cpus: u32, host_ram_mb: u64) -> Self {
        Self::recommended_for_topology(host_cpus, host_cpus, host_ram_mb)
    }

    /// Selects defaults from physical core count so `lifecycle::plan_affinity_cpus` always keeps
    /// at least one physical core (and its SMT siblings) free for VirGL, audio, and UI threads.
    pub fn recommended_for_topology(
        physical_cores: u32,
        logical_cpus: u32,
        host_ram_mb: u64,
    ) -> Self {
        let mut s = Self::default();
        if physical_cores >= 8 {
            s.vcpu_count = 6;
            s.cpu_preset = CpuPreset::Custom;
        } else if physical_cores >= 6 {
            s.vcpu_count = 4;
            s.cpu_preset = CpuPreset::High;
        } else if logical_cpus >= 8 {
            s.vcpu_count = (physical_cores.saturating_sub(1)).clamp(2, 4);
            s.cpu_preset = CpuPreset::High;
        } else {
            s.vcpu_count = (physical_cores.min(logical_cpus).saturating_sub(1)).clamp(2, 4);
            s.cpu_preset = CpuPreset::Medium;
        }
        if host_ram_mb >= 24_576 {
            s.ram_mb = 8192;
            s.ram_preset = RamPreset::Custom;
            s.graphics.max_hostmem_gb = 4;
        } else if host_ram_mb >= 16_384 {
            s.ram_mb = 6144;
            s.ram_preset = RamPreset::Custom;
            s.graphics.max_hostmem_gb = 4;
        } else if host_ram_mb >= 8_192 {
            s.ram_mb = 4096;
            s.ram_preset = RamPreset::High;
        } else {
            s.ram_mb = 2048;
            s.ram_preset = RamPreset::Medium;
        }
        s
    }

    /// Applies a device profile preset's guest identity without changing host VM CPU, RAM, FPS, or display allocation.
    pub fn apply_device_profile_preset(&mut self, preset: &DeviceProfilePreset) {
        self.device_profile.mode = DeviceProfileMode::Preset;
        self.device_profile.preset_id = preset.id.to_string();
        self.device_profile.manufacturer = preset.manufacturer.to_string();
        self.device_profile.brand = preset.brand.to_string();
        self.device_profile.model = preset.model.to_string();
        self.device_profile.carrier_code = "310260".to_string();
    }

    /// Returns a deterministic non-QEMU unicast MAC address (real mobile OUI) for this instance.
    pub fn effective_mac(&self) -> String {
        if let Some(ref mac) = self.persistent_mac {
            let trimmed = mac.trim();
            if !trimmed.is_empty() && !trimmed.to_ascii_lowercase().starts_with("52:54:00") {
                return trimmed.to_string();
            }
        }
        let h = stable_hash64(self.instance_id.as_str());
        let b3 = ((h >> 16) & 0xff) as u8;
        let b4 = ((h >> 8) & 0xff) as u8;
        let b5 = (h & 0xff) as u8;
        // OUI ac:37:43 is a genuine mobile Wi-Fi/NIC prefix, never QEMU's 52:54:00.
        format!("ac:37:43:{b3:02x}:{b4:02x}:{b5:02x}")
    }

    /// Returns a deterministic 12-character alphanumeric hardware serial number for this instance.
    pub fn effective_serial(&self) -> String {
        if let Some(ref s) = self.device_serial {
            let clean: String = s
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .take(12)
                .collect();
            if clean.len() >= 8 {
                return clean.to_ascii_uppercase();
            }
        }
        const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKLMNPQRSTUVWXYZ";
        let mut h = stable_hash64(self.instance_id.as_str()) ^ 0x9e37_79b9_7f4a_7c15;
        let mut out = String::with_capacity(12);
        for _ in 0..12 {
            h = h.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let idx = ((h >> 32) as usize) % ALPHABET.len();
            out.push(ALPHABET[idx] as char);
        }
        out
    }
}

fn stable_hash64(input: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn default_per_app_native_bridge() -> BTreeMap<String, NativeBridgeMode> {
    let mut map = BTreeMap::new();
    map.insert(
        "com.axlebolt.standoff2".to_string(),
        NativeBridgeMode::NdkTranslation,
    );
    map
}

/// Returns `true` when changing from `old` to `new` requires restarting the guest VM.
/// Live-apply properties (ASTC, audio, overlay, fullscreen stretch, ADB toggle, etc.) return `false`.
pub fn diff_restart_required(old: &InstanceSettings, new: &InstanceSettings) -> bool {
    old.android_api_level != new.android_api_level
        || old.cpu_preset != new.cpu_preset
        || old.vcpu_count != new.vcpu_count
        || old.ram_preset != new.ram_preset
        || old.ram_mb != new.ram_mb
        || old.fps_cap != new.fps_cap
        || old.high_fps_enabled != new.high_fps_enabled
        || old.ultra_high_fps_enabled != new.ultra_high_fps_enabled
        || old.display.orientation != new.display.orientation
        || old.display.width != new.display.width
        || old.display.height != new.display.height
        || old.display.dpi != new.display.dpi
        || old.graphics.renderer_api != new.graphics.renderer_api
        || old.graphics.prefer_dedicated_gpu != new.graphics.prefer_dedicated_gpu
        || old.graphics.max_hostmem_gb != new.graphics.max_hostmem_gb
        || old.abi_mode != new.abi_mode
        || old.native_bridge != new.native_bridge
        || old.per_app_native_bridge != new.per_app_native_bridge
        || old.device_profile != new.device_profile
        || old.adb.host_port != new.adb.host_port
        || old.adb.enabled != new.adb.enabled
        || old.vsync_enabled != new.vsync_enabled
        || old.hide_hypervisor != new.hide_hypervisor
        || old.guest_rpc_host_port != new.guest_rpc_host_port
        || old.shared_folders_enabled != new.shared_folders_enabled
}

// Tier 3: Per-App Settings

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub package_id: String,
    pub active_scheme_id: Option<String>,
    pub force_landscape: bool,
    pub force_portrait: bool,
    pub resolution_tier: ResolutionTier,
    pub quality_tier: QualityTier,
    pub auto_optimize: bool,
    pub mouse_sensitivity: Option<f32>,
    pub notification_mute_state: NotificationMute,
    pub onboarding_completed: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            package_id: String::new(),
            active_scheme_id: None,
            force_landscape: false,
            force_portrait: false,
            resolution_tier: ResolutionTier::Auto,
            quality_tier: QualityTier::Auto,
            auto_optimize: false,
            mouse_sensitivity: None,
            notification_mute_state: NotificationMute::NotMuted,
            onboarding_completed: false,
        }
    }
}

// Host Limits & Validation

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostLimits {
    pub logical_cores: u32,
    pub total_ram_mb: u32,
    pub primary_monitor_width: u32,
    pub primary_monitor_height: u32,
    pub is_fallback_mode: bool,
    pub is_32bit_guest: bool,
}

impl HostLimits {
    pub fn max_vcpu(&self) -> u32 {
        if self.is_fallback_mode {
            1
        } else {
            self.logical_cores.clamp(1, 16)
        }
    }

    pub fn max_ram_mb(&self) -> u32 {
        let seventy_five_pct = ((self.total_ram_mb as u64) * 3 / 4) as u32;
        let mut cap = seventy_five_pct.max(MIN_RAM_MB);
        if self.is_32bit_guest {
            cap = cap.min(4096);
        }
        if self.is_fallback_mode {
            cap = cap.min(3072);
        }
        cap
    }

    pub fn max_resolution_width(&self) -> u32 {
        MAX_STANDARD_RESOLUTION.max(self.primary_monitor_width)
    }

    pub fn max_resolution_height(&self) -> u32 {
        MAX_STANDARD_RESOLUTION.max(self.primary_monitor_height)
    }
}

impl Default for HostLimits {
    fn default() -> Self {
        Self {
            logical_cores: 8,
            total_ram_mb: 16_384,
            primary_monitor_width: 1920,
            primary_monitor_height: 1080,
            is_fallback_mode: false,
            is_32bit_guest: false,
        }
    }
}

pub fn recommended_ram_mb(limits: &HostLimits, is_primary: bool) -> u32 {
    if limits.is_fallback_mode {
        return 3072.min(limits.max_ram_mb());
    }
    let rec = if is_primary {
        if limits.total_ram_mb >= 24_576 {
            8192
        } else if limits.total_ram_mb >= 16_384 {
            6144
        } else if limits.total_ram_mb >= 8_192 {
            4096
        } else {
            2048
        }
    } else if limits.is_32bit_guest {
        1024
    } else if limits.total_ram_mb >= 16_384 {
        4096
    } else {
        2048
    };
    rec.min(limits.max_ram_mb())
}

pub fn max_fps_for_mode(high_fps_enabled: bool, ultra_high_fps_enabled: bool) -> u32 {
    if !high_fps_enabled {
        MAX_STANDARD_FPS
    } else if ultra_high_fps_enabled {
        MAX_ULTRA_HIGH_FPS
    } else {
        MAX_HIGH_FPS
    }
}

pub fn clamp_fps(fps: u32, high_fps_enabled: bool, ultra_high_fps_enabled: bool) -> u32 {
    let max = max_fps_for_mode(high_fps_enabled, ultra_high_fps_enabled);
    fps.clamp(MIN_FPS, max)
}

pub fn validate_vcpu(count: u32, limits: &HostLimits) -> Result<(), ConfigError> {
    let max = limits.max_vcpu();
    if count < 1 || count > max {
        return Err(ConfigError::InvalidVcpu { value: count, max });
    }
    Ok(())
}

pub fn validate_ram_mb(ram_mb: u32, limits: &HostLimits) -> Result<(), ConfigError> {
    let max = limits.max_ram_mb();
    if ram_mb < MIN_RAM_MB || ram_mb > max {
        return Err(ConfigError::InvalidRam {
            value: ram_mb,
            min: MIN_RAM_MB,
            max,
        });
    }
    Ok(())
}

pub fn validate_resolution(
    width: u32,
    height: u32,
    limits: &HostLimits,
) -> Result<(), ConfigError> {
    let max_w = limits.max_resolution_width();
    if width < MIN_RESOLUTION || width > max_w {
        return Err(ConfigError::InvalidResolution {
            axis: "width",
            value: width,
            min: MIN_RESOLUTION,
            max: max_w,
        });
    }
    let max_h = limits.max_resolution_height();
    if height < MIN_RESOLUTION || height > max_h {
        return Err(ConfigError::InvalidResolution {
            axis: "height",
            value: height,
            min: MIN_RESOLUTION,
            max: max_h,
        });
    }
    Ok(())
}

pub fn validate_fps(
    fps: u32,
    high_fps_enabled: bool,
    ultra_high_fps_enabled: bool,
) -> Result<(), ConfigError> {
    let max = max_fps_for_mode(high_fps_enabled, ultra_high_fps_enabled);
    if fps < MIN_FPS || fps > max {
        return Err(ConfigError::InvalidFps {
            value: fps,
            min: MIN_FPS,
            max,
        });
    }
    Ok(())
}

pub fn validate_dpi(dpi: u32) -> Result<(), ConfigError> {
    if !(MIN_DPI..=MAX_DPI).contains(&dpi) {
        return Err(ConfigError::InvalidDpi { value: dpi });
    }
    Ok(())
}

pub fn validate_port(port: u16) -> Result<(), ConfigError> {
    if port < MIN_PORT {
        return Err(ConfigError::InvalidPort {
            value: port,
            min: MIN_PORT,
        });
    }
    Ok(())
}

pub fn validate_instance_settings(
    settings: &InstanceSettings,
    limits: &HostLimits,
) -> Result<(), Vec<ConfigError>> {
    let mut errors = Vec::new();
    if let Err(e) = validate_vcpu(settings.vcpu_count, limits) {
        errors.push(e);
    }
    if let Err(e) = validate_ram_mb(settings.ram_mb, limits) {
        errors.push(e);
    }
    if let Err(e) = validate_resolution(settings.display.width, settings.display.height, limits) {
        errors.push(e);
    }
    if let Err(e) = validate_dpi(settings.display.dpi) {
        errors.push(e);
    }
    if let Err(e) = validate_fps(
        settings.fps_cap,
        settings.high_fps_enabled,
        settings.ultra_high_fps_enabled,
    ) {
        errors.push(e);
    }
    if let Err(e) = validate_port(settings.adb.host_port) {
        errors.push(e);
    }
    if let Err(e) = validate_port(settings.guest_rpc_host_port) {
        errors.push(e);
    }
    if !(1..=16).contains(&settings.graphics.max_hostmem_gb) {
        errors.push(ConfigError::InvalidHostmem {
            value: settings.graphics.max_hostmem_gb,
        });
    }
    if !settings.android_version().supports_arm32()
        && matches!(settings.abi_mode, AbiMode::Arm | AbiMode::Auto)
    {
        errors.push(ConfigError::UnsupportedArm32);
    }
    if settings.device_profile.mode == DeviceProfileMode::Preset
        && DeviceProfileCatalog::find_preset(&settings.device_profile.preset_id).is_none()
    {
        errors.push(ConfigError::UnknownDeviceProfile(
            settings.device_profile.preset_id.clone(),
        ));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub fn validate_global_settings(settings: &GlobalSettings) -> Result<(), Vec<ConfigError>> {
    let mut errors = Vec::new();
    if !settings.ui_scale.is_finite() || !(0.75..=2.0).contains(&settings.ui_scale) {
        errors.push(ConfigError::InvalidUiScale {
            value: settings.ui_scale,
        });
    }
    if let Err(e) = validate_fps(settings.manager.common_fps_cap, false, false) {
        errors.push(e);
    }
    if settings.manager.instances_per_row < 1 {
        errors.push(ConfigError::InvalidInstancesPerRow);
    }
    if settings.manager.batch_start_interval_sec > 99 {
        errors.push(ConfigError::InvalidBatchInterval {
            value: settings.manager.batch_start_interval_sec,
        });
    }
    for port in [
        settings.server_ports.agent_port,
        settings.server_ports.client_port,
        settings.server_ports.player_port,
        settings.server_ports.manager_port,
        settings.server_ports.sensor_udp_port,
    ] {
        if let Err(e) = validate_port(port) {
            errors.push(e);
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

pub fn validate_app_settings(settings: &AppSettings) -> Result<(), Vec<ConfigError>> {
    let mut errors = Vec::new();
    if settings.force_landscape && settings.force_portrait {
        errors.push(ConfigError::ConflictingAppOrientation);
    }
    if let Some(sens) = settings.mouse_sensitivity {
        if !sens.is_finite() || !(0.0..=10.0).contains(&sens) {
            errors.push(ConfigError::InvalidSensitivity { value: sens });
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// Shortcuts (all 25 actions across 5 categories)

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutCategory {
    Window,
    System,
    Android,
    Control,
    Miscellaneous,
}

impl ShortcutCategory {
    pub const ALL: [Self; 5] = [
        Self::Window,
        Self::System,
        Self::Android,
        Self::Control,
        Self::Miscellaneous,
    ];

    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::Window => "shortcut.cat.window",
            Self::System => "shortcut.cat.system",
            Self::Android => "shortcut.cat.android",
            Self::Control => "shortcut.cat.control",
            Self::Miscellaneous => "shortcut.cat.misc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShortcutAction {
    // Window (3)
    BossKey,
    ToggleFullscreen,
    OpenSettings,
    // System (5)
    VolumeUp,
    VolumeDown,
    ToggleMute,
    TakeScreenshot,
    RecordScreen,
    // Android (4)
    AndroidHome,
    AndroidBack,
    Shake,
    Rotate,
    // Control (7)
    ToggleGameControls,
    ToggleGameGuide,
    OpenControlsEditor,
    ToggleEcoMode,
    ToggleKeyOverlay,
    ToggleCursorLock,
    OpenGamepadWindow,
    // Miscellaneous (6)
    OpenMediaFolder,
    OpenMacroRecorder,
    ToggleInstanceManager,
    OpenSynchronizer,
    SetLocation,
    AutoTranslate,
}

impl ShortcutAction {
    pub const ALL: [Self; 25] = [
        Self::BossKey,
        Self::ToggleFullscreen,
        Self::OpenSettings,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::ToggleMute,
        Self::TakeScreenshot,
        Self::RecordScreen,
        Self::AndroidHome,
        Self::AndroidBack,
        Self::Shake,
        Self::Rotate,
        Self::ToggleGameControls,
        Self::ToggleGameGuide,
        Self::OpenControlsEditor,
        Self::ToggleEcoMode,
        Self::ToggleKeyOverlay,
        Self::ToggleCursorLock,
        Self::OpenGamepadWindow,
        Self::OpenMediaFolder,
        Self::OpenMacroRecorder,
        Self::ToggleInstanceManager,
        Self::OpenSynchronizer,
        Self::SetLocation,
        Self::AutoTranslate,
    ];

    pub fn id(&self) -> &'static str {
        match self {
            Self::BossKey => "window.boss_key",
            Self::ToggleFullscreen => "window.toggle_fullscreen",
            Self::OpenSettings => "window.open_settings",
            Self::VolumeUp => "system.volume_up",
            Self::VolumeDown => "system.volume_down",
            Self::ToggleMute => "system.toggle_mute",
            Self::TakeScreenshot => "system.take_screenshot",
            Self::RecordScreen => "system.record_screen",
            Self::AndroidHome => "android.home",
            Self::AndroidBack => "android.back",
            Self::Shake => "android.shake",
            Self::Rotate => "android.rotate",
            Self::ToggleGameControls => "control.toggle_game_controls",
            Self::ToggleGameGuide => "control.toggle_game_guide",
            Self::OpenControlsEditor => "control.open_controls_editor",
            Self::ToggleEcoMode => "control.toggle_eco_mode",
            Self::ToggleKeyOverlay => "control.toggle_key_overlay",
            Self::ToggleCursorLock => "control.toggle_cursor_lock",
            Self::OpenGamepadWindow => "control.open_gamepad_window",
            Self::OpenMediaFolder => "misc.open_media_folder",
            Self::OpenMacroRecorder => "misc.open_macro_recorder",
            Self::ToggleInstanceManager => "misc.toggle_instance_manager",
            Self::OpenSynchronizer => "misc.open_synchronizer",
            Self::SetLocation => "misc.set_location",
            Self::AutoTranslate => "misc.auto_translate",
        }
    }

    pub fn category(&self) -> ShortcutCategory {
        match self {
            Self::BossKey | Self::ToggleFullscreen | Self::OpenSettings => ShortcutCategory::Window,
            Self::VolumeUp
            | Self::VolumeDown
            | Self::ToggleMute
            | Self::TakeScreenshot
            | Self::RecordScreen => ShortcutCategory::System,
            Self::AndroidHome | Self::AndroidBack | Self::Shake | Self::Rotate => {
                ShortcutCategory::Android
            }
            Self::ToggleGameControls
            | Self::ToggleGameGuide
            | Self::OpenControlsEditor
            | Self::ToggleEcoMode
            | Self::ToggleKeyOverlay
            | Self::ToggleCursorLock
            | Self::OpenGamepadWindow => ShortcutCategory::Control,
            Self::OpenMediaFolder
            | Self::OpenMacroRecorder
            | Self::ToggleInstanceManager
            | Self::OpenSynchronizer
            | Self::SetLocation
            | Self::AutoTranslate => ShortcutCategory::Miscellaneous,
        }
    }

    pub fn i18n_key(&self) -> &'static str {
        match self {
            Self::BossKey => "shortcut.action.boss_key",
            Self::ToggleFullscreen => "shortcut.action.toggle_fullscreen",
            Self::OpenSettings => "shortcut.action.open_settings",
            Self::VolumeUp => "shortcut.action.volume_up",
            Self::VolumeDown => "shortcut.action.volume_down",
            Self::ToggleMute => "shortcut.action.toggle_mute",
            Self::TakeScreenshot => "shortcut.action.take_screenshot",
            Self::RecordScreen => "shortcut.action.record_screen",
            Self::AndroidHome => "shortcut.action.android_home",
            Self::AndroidBack => "shortcut.action.android_back",
            Self::Shake => "shortcut.action.shake",
            Self::Rotate => "shortcut.action.rotate",
            Self::ToggleGameControls => "shortcut.action.toggle_game_controls",
            Self::ToggleGameGuide => "shortcut.action.toggle_game_guide",
            Self::OpenControlsEditor => "shortcut.action.open_controls_editor",
            Self::ToggleEcoMode => "shortcut.action.toggle_eco_mode",
            Self::ToggleKeyOverlay => "shortcut.action.toggle_key_overlay",
            Self::ToggleCursorLock => "shortcut.action.toggle_cursor_lock",
            Self::OpenGamepadWindow => "shortcut.action.open_gamepad_window",
            Self::OpenMediaFolder => "shortcut.action.open_media_folder",
            Self::OpenMacroRecorder => "shortcut.action.open_macro_recorder",
            Self::ToggleInstanceManager => "shortcut.action.toggle_instance_manager",
            Self::OpenSynchronizer => "shortcut.action.open_synchronizer",
            Self::SetLocation => "shortcut.action.set_location",
            Self::AutoTranslate => "shortcut.action.auto_translate",
        }
    }

    pub fn default_binding(&self) -> &'static str {
        match self {
            Self::ToggleFullscreen => "F11",
            _ => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ShortcutConfig {
    pub default_modifier: Vec<String>,
    pub user_overrides: BTreeMap<ShortcutAction, String>,
}

impl Default for ShortcutConfig {
    fn default() -> Self {
        Self {
            default_modifier: vec!["Ctrl".to_string(), "Shift".to_string()],
            user_overrides: BTreeMap::new(),
        }
    }
}

impl ShortcutConfig {
    pub fn effective_binding(&self, action: ShortcutAction) -> &str {
        self.user_overrides
            .get(&action)
            .map(String::as_str)
            .unwrap_or_else(|| action.default_binding())
    }

    pub fn has_overrides(&self) -> bool {
        !self.user_overrides.is_empty()
    }

    pub fn restore_defaults(&mut self) {
        self.user_overrides.clear();
    }

    pub fn normalize_combo(raw: &str) -> String {
        let parts: Vec<&str> = raw
            .split('+')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.is_empty() {
            return String::new();
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_key = false;
        let mut main_key: Option<String> = None;

        for part in parts {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "leftctrl" | "rightctrl" | "controlleft" | "controlright" => {
                    ctrl = true
                }
                "alt" | "leftalt" | "rightalt" | "altleft" | "altright" => alt = true,
                "shift" | "leftshift" | "rightshift" | "shiftleft" | "shiftright" => shift = true,
                "super" | "meta" | "win" | "system" => super_key = true,
                other => {
                    let normalized = if other.len() == 1 {
                        other.to_ascii_uppercase()
                    } else if let Some(rest) = other.strip_prefix('f') {
                        if rest.parse::<u8>().is_ok() {
                            format!("F{rest}")
                        } else {
                            part.to_string()
                        }
                    } else {
                        part.to_string()
                    };
                    main_key = Some(normalized);
                }
            }
        }

        let Some(key) = main_key else {
            return String::new();
        };

        let mut out = Vec::new();
        if ctrl {
            out.push("Ctrl".to_string());
        }
        if alt {
            out.push("Alt".to_string());
        }
        if shift {
            out.push("Shift".to_string());
        }
        if super_key {
            out.push("Super".to_string());
        }
        out.push(key);
        out.join(" + ")
    }

    pub fn is_standalone_modifier(raw: &str) -> bool {
        let trimmed = raw.trim();
        !trimmed.is_empty() && Self::normalize_combo(trimmed).is_empty()
    }

    pub fn is_reserved_combo(combo: &str) -> bool {
        let norm = Self::normalize_combo(combo).to_ascii_lowercase();
        matches!(
            norm.as_str(),
            "ctrl + shift + 0"
                | "alt + f4"
                | "ctrl + alt + delete"
                | "ctrl + alt + del"
                | "ctrl + alt + backspace"
                | "alt + tab"
                | "super + l"
        )
    }

    pub fn set_binding(
        &mut self,
        action: ShortcutAction,
        raw_combo: &str,
        macro_shortcuts: &[(&str, &str)],
    ) -> Result<(), ConfigError> {
        let trimmed = raw_combo.trim();
        if trimmed.is_empty() {
            self.user_overrides.insert(action, String::new());
            return Ok(());
        }

        if Self::is_standalone_modifier(trimmed) {
            return Err(ConfigError::InvalidShortcut {
                combo: trimmed.to_string(),
                reason: "modifier-only binding is not allowed".to_string(),
            });
        }

        let normalized = Self::normalize_combo(trimmed);
        if Self::is_reserved_combo(&normalized) {
            return Err(ConfigError::ReservedShortcut { combo: normalized });
        }

        let needle = normalized.to_ascii_lowercase();
        for other in ShortcutAction::ALL {
            if other == action {
                continue;
            }
            let existing = self.effective_binding(other);
            if !existing.is_empty()
                && Self::normalize_combo(existing).to_ascii_lowercase() == needle
            {
                return Err(ConfigError::ShortcutConflict {
                    combo: normalized,
                    existing: other.id().to_string(),
                });
            }
        }

        for (macro_name, macro_combo) in macro_shortcuts {
            if !macro_combo.is_empty()
                && Self::normalize_combo(macro_combo).to_ascii_lowercase() == needle
            {
                return Err(ConfigError::ShortcutConflict {
                    combo: normalized,
                    existing: format!("macro:{macro_name}"),
                });
            }
        }

        if normalized == action.default_binding() {
            self.user_overrides.remove(&action);
        } else {
            self.user_overrides.insert(action, normalized);
        }
        Ok(())
    }

    pub fn find_conflicts(&self, macro_shortcuts: &[(&str, &str)]) -> Vec<(ShortcutAction, String)> {
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        let mut conflicts = Vec::new();

        for (macro_name, combo) in macro_shortcuts {
            let norm = Self::normalize_combo(combo).to_ascii_lowercase();
            if !norm.is_empty() {
                seen.insert(norm, format!("macro:{macro_name}"));
            }
        }

        for action in ShortcutAction::ALL {
            let binding = self.effective_binding(action);
            if binding.is_empty() {
                continue;
            }
            let norm = Self::normalize_combo(binding).to_ascii_lowercase();
            if let Some(existing) = seen.get(&norm) {
                conflicts.push((action, existing.clone()));
            } else {
                seen.insert(norm, action.id().to_string());
            }
        }
        conflicts
    }
}

// Android 13 Device Profile Catalog (from device_profiles.json v2.3)

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceProfilePreset {
    pub id: &'static str,
    pub label_i18n_key: &'static str,
    pub display_name: &'static str,
    pub android_version: &'static str,
    pub sdk: &'static str,
    pub manufacturer: &'static str,
    pub brand: &'static str,
    pub model: &'static str,
    pub device: &'static str,
    pub product_name: &'static str,
    pub board: &'static str,
    pub chipname: &'static str,
    pub soc_manufacturer: &'static str,
    pub soc_model: &'static str,
    pub soc_marketing_name: &'static str,
    pub cpu_cores: u32,
    pub cpu_max_mhz: u32,
    pub cpu_architecture: &'static str,
    pub cpuinfo_hardware: &'static str,
    pub ram_mb: u32,
    pub smbios_family: &'static str,
    pub default_width: u32,
    pub default_height: u32,
    pub default_dpi: u32,
    pub default_refresh_hz: u32,
    pub gl_vendor: &'static str,
    pub gl_renderer: &'static str,
    pub gl_version: &'static str,
    pub vk_vendor_id: u32,
    pub vk_device_id: u32,
    pub build_id: &'static str,
    pub display_id: &'static str,
    pub incremental: &'static str,
    pub flavor: &'static str,
    pub security_patch: &'static str,
    pub bios_date: &'static str,
    pub fingerprint: &'static str,
    pub description: &'static str,
    pub characteristics: &'static str,
    pub primary_abi: AbiMode,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarrierPreset {
    pub code: &'static str,
    pub display_name: &'static str,
    pub alpha: &'static str,
    pub iso_country: &'static str,
}

pub const DEFAULT_LOCALE_TAG: &str = "en-US";
pub const DEFAULT_TIMEZONE: &str = "America/New_York";
pub const DEFAULT_COUNTRY_CODE: &str = "US";

pub struct DeviceProfileCatalog;

impl DeviceProfileCatalog {
    const A13: [DeviceProfilePreset; 3] = [
        DeviceProfilePreset {
            id: "rog_phone_5_a13",
            label_i18n_key: "device.preset.rog_phone_5_a13",
            display_name: "ASUS ROG Phone 5 (Android 13)",
            android_version: "13",
            sdk: "33",
            manufacturer: "asus",
            brand: "asus",
            model: "ASUS_I005DA",
            device: "ASUS_I005_1",
            product_name: "WW_I005D",
            board: "lahaina",
            chipname: "SM8350",
            soc_manufacturer: "Qualcomm",
            soc_model: "SM8350",
            soc_marketing_name: "Qualcomm Snapdragon 888 5G",
            cpu_cores: 8,
            cpu_max_mhz: 2840,
            cpu_architecture: "1x Cortex-X1 @ 2.84 GHz + 3x Cortex-A78 @ 2.42 GHz + 4x Cortex-A55 @ 1.80 GHz",
            cpuinfo_hardware: "Qualcomm Technologies, Inc SM8350",
            ram_mb: 12288,
            smbios_family: "Snapdragon",
            default_width: 1080,
            default_height: 2448,
            default_dpi: 395,
            default_refresh_hz: 144,
            gl_vendor: "Qualcomm",
            gl_renderer: "Adreno (TM) 660",
            gl_version: "OpenGL ES 3.2 V@0530.0 (GIT@4435361, I86c0574636, 1612435542)",
            vk_vendor_id: 0x5143,
            vk_device_id: 0x0606_0001,
            build_id: "TKQ1.220807.001",
            display_id: "TKQ1.220807.001.WW_Phone-33.0210.0210.242-0",
            incremental: "33.0210.0210.242-0",
            flavor: "WW_I005D-user",
            security_patch: "2023-05-05",
            bios_date: "05/05/2023",
            fingerprint: "asus/WW_I005D/ASUS_I005_1:13/TKQ1.220807.001/33.0210.0210.242-0:user/release-keys",
            description: "WW_I005D-user 13 TKQ1.220807.001 33.0210.0210.242-0 release-keys",
            characteristics: "nosdcard",
            primary_abi: AbiMode::Auto64,
        },
        DeviceProfilePreset {
            id: "galaxy_s23_ultra_a13",
            label_i18n_key: "device.preset.galaxy_s23_ultra_a13",
            display_name: "Samsung Galaxy S23 Ultra (Android 13)",
            android_version: "13",
            sdk: "33",
            manufacturer: "samsung",
            brand: "samsung",
            model: "SM-S918B",
            device: "dm3q",
            product_name: "dm3qxxx",
            board: "kalama",
            chipname: "SM8550",
            soc_manufacturer: "Qualcomm",
            soc_model: "SM8550",
            soc_marketing_name: "Qualcomm Snapdragon 8 Gen 2 for Galaxy",
            cpu_cores: 8,
            cpu_max_mhz: 3360,
            cpu_architecture: "1x Cortex-X3 @ 3.36 GHz + 2x Cortex-A715 @ 2.80 GHz + 2x Cortex-A710 @ 2.80 GHz + 3x Cortex-A510 @ 2.02 GHz",
            cpuinfo_hardware: "Qualcomm Technologies, Inc KALAMA",
            ram_mb: 12288,
            smbios_family: "Snapdragon",
            default_width: 1440,
            default_height: 3088,
            default_dpi: 500,
            default_refresh_hz: 120,
            gl_vendor: "Qualcomm",
            gl_renderer: "Adreno (TM) 740",
            gl_version: "OpenGL ES 3.2 V@0676.0 (GIT@4435361, I86c0574636, 1675842110)",
            vk_vendor_id: 0x5143,
            vk_device_id: 0x0740_0001,
            build_id: "TP1A.220624.014",
            display_id: "TP1A.220624.014.S918BXXU1AWC8",
            incremental: "S918BXXU1AWC8",
            flavor: "dm3qxxx-user",
            security_patch: "2023-03-01",
            bios_date: "03/01/2023",
            fingerprint: "samsung/dm3qxxx/dm3q:13/TP1A.220624.014/S918BXXU1AWC8:user/release-keys",
            description: "dm3qxxx-user 13 TP1A.220624.014 S918BXXU1AWC8 release-keys",
            characteristics: "phone",
            primary_abi: AbiMode::Auto64,
        },
        DeviceProfilePreset {
            id: "oneplus_9_pro_a13",
            label_i18n_key: "device.preset.oneplus_9_pro_a13",
            display_name: "OnePlus 9 Pro (Android 13)",
            android_version: "13",
            sdk: "33",
            manufacturer: "OnePlus",
            brand: "OnePlus",
            model: "LE2123",
            device: "OnePlus9Pro",
            product_name: "OnePlus9Pro",
            board: "lahaina",
            chipname: "SM8350",
            soc_manufacturer: "Qualcomm",
            soc_model: "SM8350",
            soc_marketing_name: "Qualcomm Snapdragon 888 5G",
            cpu_cores: 8,
            cpu_max_mhz: 2840,
            cpu_architecture: "1x Cortex-X1 @ 2.84 GHz + 3x Cortex-A78 @ 2.42 GHz + 4x Cortex-A55 @ 1.80 GHz",
            cpuinfo_hardware: "Qualcomm Technologies, Inc SM8350",
            ram_mb: 12288,
            smbios_family: "Snapdragon",
            default_width: 1440,
            default_height: 3216,
            default_dpi: 525,
            default_refresh_hz: 120,
            gl_vendor: "Qualcomm",
            gl_renderer: "Adreno (TM) 660",
            gl_version: "OpenGL ES 3.2 V@0530.0 (GIT@4435361, I86c0574636, 1612435542)",
            vk_vendor_id: 0x5143,
            vk_device_id: 0x0606_0001,
            build_id: "TP1A.220905.001",
            display_id: "LE2123_13.1.0.592(EX01)",
            incremental: "R.141a199-1-e0",
            flavor: "OnePlus9Pro-user",
            security_patch: "2023-11-05",
            bios_date: "11/05/2023",
            fingerprint: "OnePlus/OnePlus9Pro/OnePlus9Pro:13/TP1A.220905.001/R.141a199-1-e0:user/release-keys",
            description: "OnePlus9Pro-user 13 TP1A.220905.001 R.141a199-1-e0 release-keys",
            characteristics: "nosdcard",
            primary_abi: AbiMode::Auto64,
        },
    ];

    pub const PRESETS: [DeviceProfilePreset; 6] = [
        Self::A13[0],
        Self::A13[1],
        Self::A13[2],
        DeviceProfilePreset {
            id: "rog_phone_5_a17",
            label_i18n_key: "device.preset.rog_phone_5_a17",
            display_name: "ASUS ROG Phone 5 (Android 17)",
            android_version: "17",
            sdk: "37",
            build_id: "CP2A.260605.016",
            display_id: "CP2A.260605.016.37.0210.0210.242-0",
            incremental: "37.0210.0210.242-0",
            security_patch: "2026-11-01",
            bios_date: "11/01/2026",
            fingerprint: "asus/WW_I005D/ASUS_I005_1:17/CP2A.260605.016/37.0210.0210.242-0:user/release-keys",
            description: "WW_I005D-user 17 CP2A.260605.016 37.0210.0210.242-0 release-keys",
            ..Self::A13[0]
        },
        DeviceProfilePreset {
            id: "galaxy_s23_ultra_a17",
            label_i18n_key: "device.preset.galaxy_s23_ultra_a17",
            display_name: "Samsung Galaxy S23 Ultra (Android 17)",
            android_version: "17",
            sdk: "37",
            build_id: "CP2A.260605.016",
            display_id: "CP2A.260605.016.S918BXXU9EZK1",
            incremental: "S918BXXU9EZK1",
            security_patch: "2026-11-01",
            bios_date: "11/01/2026",
            fingerprint: "samsung/dm3qxxx/dm3q:17/CP2A.260605.016/S918BXXU9EZK1:user/release-keys",
            description: "dm3qxxx-user 17 CP2A.260605.016 S918BXXU9EZK1 release-keys",
            ..Self::A13[1]
        },
        DeviceProfilePreset {
            id: "oneplus_9_pro_a17",
            label_i18n_key: "device.preset.oneplus_9_pro_a17",
            display_name: "OnePlus 9 Pro (Android 17)",
            android_version: "17",
            sdk: "37",
            build_id: "CP2A.260605.016",
            display_id: "CP2A.260605.016.LE2123_17.0.0.592",
            incremental: "LE2123_17.0.0.592",
            security_patch: "2026-11-01",
            bios_date: "11/01/2026",
            fingerprint: "OnePlus/OnePlus9Pro/OnePlus9Pro:17/CP2A.260605.016/LE2123_17.0.0.592:user/release-keys",
            description: "OnePlus9Pro-user 17 CP2A.260605.016 LE2123_17.0.0.592 release-keys",
            ..Self::A13[2]
        },
    ];

    pub fn presets_for(api: u32) -> &'static [DeviceProfilePreset] {
        match AndroidVersion::from_api_level(api) {
            AndroidVersion::Android13 => &Self::A13,
            AndroidVersion::Android17 => &Self::PRESETS[Self::A13.len()..],
        }
    }

    pub fn resolve_for(api: u32, id: &str) -> &'static DeviceProfilePreset {
        let model = Self::resolve_preset(id).model;
        let presets = Self::presets_for(api);
        presets
            .iter()
            .find(|p| p.model == model)
            .unwrap_or(&presets[0])
    }

    pub const CARRIERS: [CarrierPreset; 4] = [
        CarrierPreset {
            code: "310260",
            display_name: "T-Mobile US (310-260)",
            alpha: "T-Mobile",
            iso_country: "us",
        },
        CarrierPreset {
            code: "25001",
            display_name: "MTS RU (250-01)",
            alpha: "MTS RUS",
            iso_country: "ru",
        },
        CarrierPreset {
            code: "26201",
            display_name: "Telekom DE (262-01)",
            alpha: "Telekom.de",
            iso_country: "de",
        },
        CarrierPreset {
            code: "44010",
            display_name: "NTT Docomo JP (440-10)",
            alpha: "NTT DOCOMO",
            iso_country: "jp",
        },
    ];

    /// Maps a preset ID (including legacy IDs from older configs) to a preset.
    pub fn find_preset(id: &str) -> Option<&'static DeviceProfilePreset> {
        if let Some(exact) = Self::PRESETS.iter().find(|p| p.id == id) {
            return Some(exact);
        }
        match id {
            "phone_flagship_qhd" | "tablet_high_res" => Self::PRESETS.get(1),
            "phone_flagship_fhd" => Self::PRESETS.get(2),
            "phone_gaming_high_fps"
            | "tablet_standard"
            | "phone_compact_fhd"
            | "phone_standard_hd" => Self::PRESETS.first(),
            _ => None,
        }
    }

    /// Always returns a valid preset, falling back to `rog_phone_5_a13`.
    pub fn resolve_preset(id: &str) -> &'static DeviceProfilePreset {
        Self::find_preset(id).unwrap_or(&Self::PRESETS[0])
    }

    pub fn find_carrier(code: &str) -> Option<&'static CarrierPreset> {
        Self::CARRIERS.iter().find(|c| c.code == code)
    }

    pub fn resolve_carrier(code: &str) -> &'static CarrierPreset {
        Self::find_carrier(code).unwrap_or(&Self::CARRIERS[0])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn versioned_profiles_and_legacy_configs() {
        let old: InstanceSettings = toml::from_str("").unwrap();
        assert_eq!(old.android_api_level, 33);
        let mut new = old
            .clone()
            .for_android_version(AndroidVersion::Android17, true);
        assert!(diff_restart_required(
            &old,
            &InstanceSettings {
                android_api_level: 37,
                ..old.clone()
            }
        ));
        assert_eq!(new.graphics.renderer_api, RendererMode::MesaVenus);
        assert_eq!(new.device_profile.preset_id, "rog_phone_5_a17");
        assert_eq!(
            new.per_app_native_bridge["com.axlebolt.standoff2"],
            NativeBridgeMode::NdkTranslation
        );
        for p in DeviceProfileCatalog::presets_for(33) {
            let upgraded = DeviceProfileCatalog::resolve_for(37, p.id);
            assert_eq!(p.model, upgraded.model);
            assert!(upgraded.fingerprint.contains(":17/CP2A.260605.016/"));
            assert_eq!(DeviceProfileCatalog::resolve_for(33, upgraded.id), p);
        }
        let limits = HostLimits::default();
        assert!(validate_instance_settings(&new, &limits).is_ok());
        new.abi_mode = AbiMode::Arm;
        assert!(validate_instance_settings(&new, &limits).is_err());
    }

    #[test]
    fn atomic_toml_and_json_roundtrip() {
        let tmp = tempdir().expect("tempdir");
        let toml_path = tmp.path().join("settings.toml");
        let mut gs = GlobalSettings {
            theme: ThemeKind::Light,
            locale: "ru-RU".to_string(),
            ui_scale: 1.25,
            ..Default::default()
        };
        save_toml(&toml_path, &gs).expect("save_toml");
        let loaded: GlobalSettings = load_toml(&toml_path).expect("load_toml");
        assert_eq!(gs, loaded);

        // Second save creates .bak
        gs.first_run_completed = true;
        save_toml(&toml_path, &gs).expect("second save_toml");
        assert!(tmp.path().join("settings.toml.bak").exists());

        let json_path = tmp.path().join("shortcuts.json");
        let mut sc = ShortcutConfig::default();
        sc.set_binding(ShortcutAction::TakeScreenshot, "Ctrl+Shift+S", &[])
            .expect("bind screenshot");
        save_json(&json_path, &sc).expect("save_json");
        let loaded_sc: ShortcutConfig = load_json(&json_path).expect("load_json");
        assert_eq!(sc, loaded_sc);
    }

    #[test]
    fn validation_enforces_hardware_bounds() {
        let limits = HostLimits {
            logical_cores: 6,
            total_ram_mb: 8192,
            primary_monitor_width: 1920,
            primary_monitor_height: 1080,
            is_fallback_mode: false,
            is_32bit_guest: false,
        };
        assert!(validate_vcpu(6, &limits).is_ok());
        assert!(validate_vcpu(7, &limits).is_err());
        assert!(validate_vcpu(0, &limits).is_err());
        assert!(validate_ram_mb(600, &limits).is_ok());
        assert!(validate_ram_mb(599, &limits).is_err());
        assert!(validate_ram_mb(6144, &limits).is_ok());
        assert!(validate_ram_mb(6145, &limits).is_err());
        assert!(validate_resolution(1280, 720, &limits).is_ok());
        assert!(validate_resolution(640, 480, &limits).is_ok());
        assert!(validate_resolution(1440, 1080, &limits).is_ok());
        assert!(validate_resolution(479, 480, &limits).is_err());
        assert!(validate_resolution(3841, 720, &limits).is_err());
        assert!(validate_dpi(160).is_ok());
        assert!(validate_dpi(240).is_ok());
        assert!(validate_dpi(320).is_ok());
        assert!(validate_dpi(395).is_ok());
        assert!(validate_dpi(500).is_ok());
        assert!(validate_dpi(525).is_ok());
        assert!(validate_dpi(119).is_err());
        assert!(validate_dpi(641).is_err());
        assert!(validate_fps(60, false, false).is_ok());
        assert!(validate_fps(61, false, false).is_err());
        assert!(validate_fps(120, false, true).is_err());
        assert!(validate_fps(240, true, false).is_ok());
        assert!(validate_fps(241, true, false).is_err());
        assert!(validate_fps(1000, true, true).is_ok());
        assert!(validate_fps(1001, true, true).is_err());
        assert_eq!(max_fps_for_mode(false, false), 60);
        assert_eq!(max_fps_for_mode(false, true), 60);
        assert_eq!(max_fps_for_mode(true, false), 240);
        assert_eq!(max_fps_for_mode(true, true), 1000);
        assert_eq!(clamp_fps(1000, true, false), 240);
        assert_eq!(clamp_fps(1000, true, true), 1000);
        assert_eq!(clamp_fps(1200, true, true), 1000);
        assert!(validate_port(5555).is_ok());
        assert!(validate_port(80).is_err());

        let fallback = HostLimits {
            is_fallback_mode: true,
            ..limits
        };
        assert_eq!(fallback.max_vcpu(), 1);
        assert_eq!(fallback.max_ram_mb(), 3072);

        let default_inst = InstanceSettings::default();
        assert!(validate_instance_settings(&default_inst, &limits).is_ok());
    }

    #[test]
    fn diff_restart_required_distinguishes_live_vs_restart() {
        let base = InstanceSettings::default();
        let mut live = base.clone();
        live.show_fps_overlay = true;
        live.graphics.astc_mode = AstcMode::Hardware;
        live.audio.volume = 42;
        live.audio.muted = true;
        live.audio.profile = AudioProfile::Footsteps;
        live.display.stretch_fullscreen = true;
        live.first_boot_completed = true;
        assert!(!diff_restart_required(&base, &live));

        let mut restart_vsync = base.clone();
        restart_vsync.vsync_enabled = true;
        assert!(diff_restart_required(&base, &restart_vsync));

        let mut restart_adb = base.clone();
        restart_adb.adb.enabled = true;
        assert!(diff_restart_required(&base, &restart_adb));

        let mut restart_hide_hv = base.clone();
        restart_hide_hv.hide_hypervisor = true;
        assert!(diff_restart_required(&base, &restart_hide_hv));

        let mut restart_fps = base.clone();
        restart_fps.fps_cap = 1000;
        assert!(diff_restart_required(&base, &restart_fps));

        let mut restart_high_fps = base.clone();
        restart_high_fps.high_fps_enabled = false;
        assert!(diff_restart_required(&base, &restart_high_fps));

        let mut restart_ultra_fps = base.clone();
        restart_ultra_fps.ultra_high_fps_enabled = true;
        assert!(diff_restart_required(&base, &restart_ultra_fps));

        let legacy_toml = "instance_id = \"default\"\n[display]\nwidth = 1440\nheight = 1080\n";
        let legacy: InstanceSettings = toml::from_str(legacy_toml).expect("parse legacy toml");
        assert!(!legacy.display.stretch_fullscreen);
        assert!(!legacy.first_boot_completed);
        assert!(!legacy.ultra_high_fps_enabled);
        assert_eq!(legacy.audio.profile, AudioProfile::Standard);

        let mut with_profile = base.clone();
        with_profile.audio.profile = AudioProfile::Night;
        let ser = toml::to_string(&with_profile).expect("serialize audio profile");
        let parsed: InstanceSettings = toml::from_str(&ser).expect("deserialize audio profile");
        assert_eq!(parsed.audio.profile, AudioProfile::Night);

        let mut restart_profile = base.clone();
        restart_profile.device_profile.preset_id = "galaxy_s23_ultra_a13".to_string();
        assert!(diff_restart_required(&base, &restart_profile));

        let mut restart = base.clone();
        restart.vcpu_count = 8;
        assert!(diff_restart_required(&base, &restart));

        let mut restart_res = base.clone();
        restart_res.display.width = 1920;
        restart_res.display.height = 1080;
        assert!(diff_restart_required(&base, &restart_res));

        let mut restart_gpu = base.clone();
        restart_gpu.graphics.renderer_api = RendererMode::MesaVenus;
        assert!(diff_restart_required(&base, &restart_gpu));

        let mut restart_abi = base.clone();
        restart_abi.abi_mode = AbiMode::Arm64;
        assert!(diff_restart_required(&base, &restart_abi));

        assert_eq!(
            base.per_app_native_bridge.get("com.axlebolt.standoff2"),
            Some(&NativeBridgeMode::NdkTranslation)
        );
        let mut restart_bridge = base.clone();
        restart_bridge
            .per_app_native_bridge
            .insert("com.example.game".to_string(), NativeBridgeMode::NdkTranslation);
        assert!(diff_restart_required(&base, &restart_bridge));
    }

    #[test]
    fn shortcut_rules_conflicts_and_reserved_combos() {
        assert_eq!(ShortcutAction::ALL.len(), 25);
        let mut cfg = ShortcutConfig::default();
        assert_eq!(cfg.effective_binding(ShortcutAction::ToggleFullscreen), "F11");

        // Conflict with default F11
        let err = cfg
            .set_binding(ShortcutAction::OpenSettings, "f11", &[])
            .unwrap_err();
        assert!(matches!(err, ConfigError::ShortcutConflict { .. }));

        // Conflict with macro shortcut
        let err = cfg
            .set_binding(
                ShortcutAction::Shake,
                "Ctrl+Alt+M",
                &[("farm", "Ctrl + Alt + m")],
            )
            .unwrap_err();
        assert!(matches!(err, ConfigError::ShortcutConflict { .. }));

        // Reserved OS combinations blocked
        for reserved in ["Ctrl+Shift+0", "Alt+F4", "Ctrl+Alt+Delete", "Alt+Tab"] {
            let err = cfg
                .set_binding(ShortcutAction::Rotate, reserved, &[])
                .unwrap_err();
            assert!(matches!(err, ConfigError::ReservedShortcut { .. }));
        }

        // Standalone modifiers rejected
        assert!(cfg
            .set_binding(ShortcutAction::Rotate, "LeftCtrl", &[])
            .is_err());

        // Valid bind and restore defaults
        cfg.set_binding(ShortcutAction::TakeScreenshot, "Ctrl+Shift+S", &[])
            .expect("valid bind");
        assert!(cfg.has_overrides());
        cfg.restore_defaults();
        assert!(!cfg.has_overrides());
    }

    #[test]
    fn device_profile_catalog_contains_android13_presets_and_legacy_aliases() {
        assert_eq!(DeviceProfileCatalog::presets_for(33).len(), 3);
        assert!(DeviceProfileCatalog::find_preset("rog_phone_5_a13").is_some());
        assert!(DeviceProfileCatalog::find_preset("galaxy_s23_ultra_a13").is_some());
        assert!(DeviceProfileCatalog::find_preset("oneplus_9_pro_a13").is_some());
        assert_eq!(
            DeviceProfileCatalog::resolve_preset("tablet_standard").id,
            "rog_phone_5_a13"
        );
        assert_eq!(
            DeviceProfileCatalog::resolve_preset("phone_gaming_high_fps").id,
            "rog_phone_5_a13"
        );
        assert_eq!(
            DeviceProfileCatalog::resolve_preset("phone_flagship_qhd").id,
            "galaxy_s23_ultra_a13"
        );
        let us = DeviceProfileCatalog::resolve_carrier("310260");
        assert_eq!(us.alpha, "T-Mobile");
        assert_eq!(us.iso_country, "us");
    }

    #[test]
    fn apply_device_profile_preset_preserves_host_vm_resources() {
        let mut inst = InstanceSettings {
            cpu_preset: CpuPreset::Custom,
            vcpu_count: 6,
            ram_preset: RamPreset::Custom,
            ram_mb: 6144,
            fps_cap: 144,
            high_fps_enabled: true,
            ..Default::default()
        };
        inst.display.width = 1600;
        inst.display.height = 900;
        inst.display.dpi = 240;

        let s23 = DeviceProfileCatalog::resolve_preset("galaxy_s23_ultra_a13");
        inst.apply_device_profile_preset(s23);

        assert_eq!(inst.device_profile.mode, DeviceProfileMode::Preset);
        assert_eq!(inst.device_profile.preset_id, "galaxy_s23_ultra_a13");
        assert_eq!(inst.device_profile.manufacturer, "samsung");
        assert_eq!(inst.device_profile.brand, "samsung");
        assert_eq!(inst.device_profile.model, "SM-S918B");
        assert_eq!(inst.device_profile.carrier_code, "310260");

        assert_eq!(inst.cpu_preset, CpuPreset::Custom);
        assert_eq!(inst.vcpu_count, 6);
        assert_eq!(inst.ram_preset, RamPreset::Custom);
        assert_eq!(inst.ram_mb, 6144);
        assert_eq!(inst.fps_cap, 144);
        assert!(inst.high_fps_enabled);
        assert_eq!(inst.display.width, 1600);
        assert_eq!(inst.display.height, 900);
        assert_eq!(inst.display.dpi, 240);
    }

    #[test]
    fn recommended_for_topology_reserves_physical_cores_for_host_pinning() {
        let ryzen_8c_16t = InstanceSettings::recommended_for_topology(8, 16, 32_768);
        assert_eq!(ryzen_8c_16t.vcpu_count, 6);
        assert!(ryzen_8c_16t.vcpu_count < 8);

        let six_core = InstanceSettings::recommended_for_topology(6, 12, 16_384);
        assert_eq!(six_core.vcpu_count, 4);

        let quad_core_smt = InstanceSettings::recommended_for_topology(4, 8, 16_384);
        assert_eq!(quad_core_smt.vcpu_count, 3);

        let quad_core = InstanceSettings::recommended_for_topology(4, 4, 8_192);
        assert_eq!(quad_core.vcpu_count, 3);

        let dual_core = InstanceSettings::recommended_for_topology(2, 2, 4_096);
        assert_eq!(dual_core.vcpu_count, 2);
    }
}
