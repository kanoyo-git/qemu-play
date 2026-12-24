use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::CoreError;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct InstanceId(String);

impl InstanceId {
    pub const DEFAULT_ID: &'static str = "default";

    pub fn new(raw: impl Into<String>) -> Result<Self, CoreError> {
        let s = raw.into();
        if s.is_empty() || s.len() > 64 {
            return Err(CoreError::InvalidId(
                "instance id must be 1..=64 ASCII characters".to_string(),
            ));
        }
        if !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(CoreError::InvalidId(format!(
                "instance id '{s}' contains invalid characters"
            )));
        }
        Ok(Self(s))
    }

    pub fn default_instance() -> Self {
        Self(Self::DEFAULT_ID.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for InstanceId {
    fn default() -> Self {
        Self::default_instance()
    }
}

impl fmt::Display for InstanceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for InstanceId {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

impl TryFrom<String> for InstanceId {
    type Error = CoreError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<InstanceId> for String {
    fn from(value: InstanceId) -> Self {
        value.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstanceInfo {
    pub id: InstanceId,
    pub display_name: String,
    pub is_default: bool,
    pub android_api_level: u32,
    pub abi_mode: AbiMode,
    pub state: InstanceState,
    pub vcpu_count: u32,
    pub ram_mb: u32,
    pub fps_cap: u32,
    pub width: u32,
    pub height: u32,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InstanceState {
    #[default]
    Stopped,
    Running,
    Deleting,
    Stopping,
    Creating,
    Downloading,
    Installing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlayerState {
    #[default]
    Init,
    Starting,
    WaitingForNetwork,
    Running,
    ShuttingDown,
    Stopping,
    Stopped,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootMilestone {
    ProcessStarted,
    DisksValidated,
    GraphicsReady,
    KernelBooting,
    GuestDaemonReady,
    BootCompleted,
}

/// The TOML representation remains the numeric API level for backwards compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AndroidVersion {
    #[default]
    Android13,
    Android17,
}

impl AndroidVersion {
    pub fn from_api_level(api: u32) -> Self {
        match api {
            37 => Self::Android17,
            _ => Self::Android13,
        }
    }

    pub fn api_level(self) -> u32 {
        match self {
            Self::Android13 => 33,
            Self::Android17 => 37,
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::Android13 => "13",
            Self::Android17 => "17",
        }
    }

    pub fn supports_arm32(self) -> bool {
        self == Self::Android13
    }

    pub fn default_renderer(self) -> RendererMode {
        match self {
            Self::Android13 => RendererMode::VirGl,
            Self::Android17 => RendererMode::MesaVenus,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RendererMode {
    #[default]
    VirGl,
    MesaVenus,
    RutabagaVulkan,
    Software,
}

impl RendererMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::VirGl => "virgl",
            Self::MesaVenus => "mesa_venus",
            Self::RutabagaVulkan => "rutabaga_vulkan",
            Self::Software => "software",
        }
    }

    pub fn is_hardware(&self) -> bool {
        !matches!(self, Self::Software)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NativeBridgeMode {
    #[default]
    Teto,
    NdkTranslation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AstcMode {
    Disabled,
    Software,
    #[default]
    SoftwareCache,
    Hardware,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AbiMode {
    Auto,
    Arm,
    #[default]
    Auto64,
    Arm64,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OrientationMode {
    #[default]
    Landscape,
    Portrait,
    Custom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExitBehavior {
    #[default]
    CloseCurrent,
    CloseAll,
    RestartCurrent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NativeGamepadMode {
    ForceOn,
    ForceOff,
    #[default]
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioProfile {
    #[default]
    Standard,
    Footsteps,
    Gaming,
    BassBoost,
    Voice,
    Night,
}

impl AudioProfile {
    pub const ALL: [Self; 6] = [
        Self::Standard,
        Self::Footsteps,
        Self::Gaming,
        Self::BassBoost,
        Self::Voice,
        Self::Night,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Footsteps => "footsteps",
            Self::Gaming => "gaming",
            Self::BassBoost => "bass_boost",
            Self::Voice => "voice",
            Self::Night => "night",
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Standard => "audio.profile_standard",
            Self::Footsteps => "audio.profile_footsteps",
            Self::Gaming => "audio.profile_gaming",
            Self::BassBoost => "audio.profile_bass_boost",
            Self::Voice => "audio.profile_voice",
            Self::Night => "audio.profile_night",
        }
    }

    pub fn desc_key(self) -> &'static str {
        match self {
            Self::Standard => "audio.profile_standard_desc",
            Self::Footsteps => "audio.profile_footsteps_desc",
            Self::Gaming => "audio.profile_gaming_desc",
            Self::BassBoost => "audio.profile_bass_boost_desc",
            Self::Voice => "audio.profile_voice_desc",
            Self::Night => "audio.profile_night_desc",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum NotificationMute {
    #[default]
    NotMuted,
    AutoHide,
    Muted1Hour,
    Muted1Day,
    Muted1Week,
    MutedForever,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GpuVendor {
    Nvidia,
    Amd,
    Intel,
    #[default]
    Unknown,
}

impl GpuVendor {
    pub fn from_pci_vendor_id(vendor_id: u16) -> Self {
        match vendor_id {
            0x10de => Self::Nvidia,
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub vendor: GpuVendor,
    pub vendor_id: u16,
    pub device_id: u16,
    pub name: String,
    pub render_node: PathBuf,
    pub driver: String,
    pub supports_vulkan: bool,
    pub supports_astc_hw: bool,
    pub is_discrete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppEntry {
    pub package_id: String,
    pub label: String,
    pub version_name: String,
    pub version_code: u64,
    pub launch_activity: Option<String>,
    pub is_system: bool,
    pub icon_path: Option<PathBuf>,
    pub install_state: AppInstallState,
    pub has_notification: bool,
    pub requires_gles3: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AppInstallState {
    #[default]
    Installed,
    Installing(f32),
    Launching,
    Error(InstallErrorKind),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationItem {
    pub id: String,
    pub app_package: Option<String>,
    pub title: String,
    pub body: String,
    pub timestamp_epoch_s: i64,
    pub is_important: bool,
    pub read: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallStage {
    Preparing,
    WaitingForInstance,
    ExtractingBundle,
    InstallingApks,
    CopyingObb,
    Finalizing,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InstallProgress {
    pub package_name: String,
    pub stage: InstallStage,
    pub fraction: f32,
    pub queued_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallErrorKind {
    AlreadyInProgress,
    RuntimeUnreachable,
    RuntimeStopped,
    GuestNotReady,
    HostDiskFull,
    TransferFailed,
    AlreadyExists,
    SignatureMismatch,
    VersionDowngrade,
    InsufficientGuestStorage,
    AbiIncompatible,
    Arm32Unsupported,
    SdkIncompatible,
    MissingFeature,
    InvalidArchive,
    InvalidBundle,
    ObbFailed,
    Other(i32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct EcoModeState {
    pub enabled: bool,
    pub target_fps: u32,
    pub muted_by_eco: bool,
}

impl Default for EcoModeState {
    fn default() -> Self {
        Self {
            enabled: false,
            target_fps: 1,
            muted_by_eco: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowArrangeLayout {
    #[default]
    Spread,
    Overlay,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerPreferences {
    pub common_fps_cap: u32,
    pub mute_all: bool,
    pub suppress_controls_guide: bool,
    pub remember_window_position: bool,
    pub arrange_mode: WindowArrangeLayout,
    pub instances_per_row: u32,
    pub batch_start_interval_sec: u32,
}

impl Default for ManagerPreferences {
    fn default() -> Self {
        Self {
            common_fps_cap: 60,
            mute_all: false,
            suppress_controls_guide: false,
            remember_window_position: true,
            arrange_mode: WindowArrangeLayout::Spread,
            instances_per_row: 2,
            batch_start_interval_sec: 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedLocation {
    pub id: String,
    pub name: String,
    pub latitude: f64,
    pub longitude: f64,
    pub is_recent: bool,
}

impl SavedLocation {
    pub fn validate(&self) -> Result<(), CoreError> {
        if !self.latitude.is_finite() || !(-90.0..=90.0).contains(&self.latitude) {
            return Err(CoreError::InvalidLocation(format!(
                "latitude {} out of range -90..=90",
                self.latitude
            )));
        }
        if !self.longitude.is_finite() || !(-180.0..=180.0).contains(&self.longitude) {
            return Err(CoreError::InvalidLocation(format!(
                "longitude {} out of range -180..=180",
                self.longitude
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ThemeKind {
    #[default]
    Dark,
    Light,
}

impl ThemeKind {
    pub fn css_filename(&self) -> &'static str {
        match self {
            Self::Dark => "dark.css",
            Self::Light => "light.css",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScreenshotFormat {
    #[default]
    Png,
    Jpeg,
    Webp,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionTier {
    #[default]
    Auto,
    Hd720,
    Fhd1080,
    Qhd1440,
    Uhd2160,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityTier {
    #[default]
    Auto,
    Smooth,
    Balanced,
    Hd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CpuPreset {
    Low,
    #[default]
    Medium,
    High,
    Custom,
}

impl CpuPreset {
    pub fn resolve_cores(&self, max_vcpu: u32, custom_cores: u32) -> u32 {
        match self {
            Self::Low => 1,
            Self::Medium => max_vcpu.clamp(1, 2),
            Self::High => max_vcpu.clamp(1, 4),
            Self::Custom => custom_cores.clamp(1, max_vcpu.max(1)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RamPreset {
    Low,
    #[default]
    Medium,
    High,
    Custom,
}

impl RamPreset {
    pub fn resolve_ram_mb(
        &self,
        host_ram_mb: u32,
        host_logical_cores: u32,
        max_ram_mb: u32,
        custom_ram_mb: u32,
    ) -> u32 {
        let high_end = host_ram_mb >= 7783 && host_logical_cores >= 8;
        match self {
            Self::Low => max_ram_mb.min(1024),
            Self::Medium => max_ram_mb.min(2048),
            Self::High => {
                if high_end {
                    max_ram_mb.min(4096)
                } else {
                    max_ram_mb.min(3072)
                }
            }
            Self::Custom => custom_ram_mb.clamp(600, max_ram_mb.max(600)),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowGeometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct LocalizedText {
    pub en_us: String,
    pub ru_ru: String,
}

impl LocalizedText {
    pub fn new(en_us: impl Into<String>, ru_ru: impl Into<String>) -> Self {
        Self {
            en_us: en_us.into(),
            ru_ru: ru_ru.into(),
        }
    }
}
