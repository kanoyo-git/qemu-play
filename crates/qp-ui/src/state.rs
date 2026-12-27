//! Shared application state coordinating XDG config, QEMU runners, low-latency input,
//! package installation, media capture, macros, sync, eco mode, and UI event forwarding.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded, Receiver, Sender};
use parking_lot::{Condvar, Mutex};
use qp_core::config::{
    load_json, load_toml, save_json, save_toml, write_atomic, GlobalSettings, InstanceSettings,
    ShortcutConfig,
};
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::keymap::{
    empty_passthrough_scheme_file, load_builtin_profile, ControlScheme, ControlSchemeFile,
};
use qp_core::models::{
    AppEntry, BootMilestone, EcoModeState, GpuInfo, InstallProgress, InstanceId, InstanceState,
    NotificationItem, NotificationMute, OrientationMode, PlayerState, ThemeKind,
};
use qp_core::paths::AppPaths;
use qp_guest::adb::AdbClient;
use qp_guest::apps::{launch_app, list_installed_apps, stop_app, uninstall_app};
use qp_guest::capture::{
    save_screenshot_rgba_named, RecordingConfig, RecordingContainer, ScreenRecorder,
};
use qp_guest::clipboard::{type_unicode_text, ClipboardSyncGuard};
use qp_guest::hardware::{
    free_guest_memory, nav_back, nav_home, nav_recents, swap_orientation, trigger_shake,
    AudioController, LocationStore,
};
use qp_guest::installer::PackageInstaller;
use qp_guest::media::{import_host_file, open_media_folder};
use qp_guest::ports::{PortAllocator, DEFAULT_FORWARD_SCAN_RANGE};
use qp_input::eco::EcoController;
use qp_input::engine::SchemeStore;
use qp_input::macro_engine::MacroLibrary;
use qp_input::sink::{GuestOrientation, HostInputEvent, ViewportGeometry};
use qp_input::sync::SyncRegistry;
use qp_input::worker::{InputHandle, InputRuntime, InputRuntimeConfig};
use qp_qemu::command::{AudioDeviceKind, VmLaunchSpec};
use qp_qemu::gpu::{probe_host_capabilities, select_gpu, HostCapabilities};
use qp_qemu::lifecycle::{AdbBootProbe, GuestCommandSender, InstanceRunner, LifecycleEvent};
use qp_qemu::provision::{
    create_sparse_userdata, ensure_initrd_current, ensure_teto_overlay, resolve_a17_kernel_bzimage,
    resolve_kernel_bzimage,
    ensure_a17_runtime, resolve_qemu_binary, InitrdPatchConfig, ProvisionStage, DEFAULT_USERDATA_SIZE_GB, TETO_OVERLAY_FILENAME,
};
use qp_qemu::FrameMailbox;
use tracing::{debug, error, info, warn};

const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CLIPBOARD_DEDUP_WINDOW: Duration = Duration::from_millis(500);
const RECORDING_CHANNEL_CAPACITY: usize = 4;
const RECORDING_EXIT_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
struct AudioCommand {
    instance_id: InstanceId,
    volume: u8,
    muted: bool,
    mute_all: bool,
    qemu_pid: Option<u32>,
    hint: String,
    all_instances: Vec<(InstanceId, Option<u32>)>,
    guest_tx: Option<GuestCommandSender>,
}

fn android_volume_cmd(volume: u8) -> String {
    format!("QP_CMD:VOL:{}", volume.min(100))
}

type MuteAllRequest = (bool, Vec<(InstanceId, Option<u32>)>);

struct AudioWorkerState {
    pending: HashMap<InstanceId, AudioCommand>,
    latest_mute_all: Option<MuteAllRequest>,
    shutdown: bool,
}

#[derive(Clone)]
pub struct AudioWorkerHandle {
    state: Arc<(Mutex<AudioWorkerState>, Condvar)>,
}

impl AudioWorkerHandle {
    fn spawn() -> Option<Self> {
        // Android STREAM_MUSIC volume works over ctrl.sock without host audio tools, so keep
        // the worker running even when wpctl/pactl is unavailable on the host.
        let mut ctrl = match AudioController::discover() {
            Ok(ctrl) => Some(ctrl),
            Err(e) => {
                debug!("host audio controller unavailable ({e}); using guest volume control only");
                None
            }
        };
        let state = Arc::new((
            Mutex::new(AudioWorkerState {
                pending: HashMap::new(),
                latest_mute_all: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        if let Err(err) = thread::Builder::new()
            .name("qp-audio-ctl".to_string())
            .spawn(move || {
                let mut last_guest_vol: HashMap<InstanceId, (Option<u32>, u8)> = HashMap::new();
                let mut host_unity_pid: HashMap<InstanceId, Option<u32>> = HashMap::new();
                let mut last_mute_all: Option<MuteAllRequest> = None;
                loop {
                    let (cmds, mute_all_req) = {
                        let (lock, cv) = &*worker_state;
                        let mut guard = lock.lock();
                        while guard.pending.is_empty()
                            && guard.latest_mute_all.is_none()
                            && !guard.shutdown
                        {
                            cv.wait(&mut guard);
                        }
                        if guard.shutdown
                            && guard.pending.is_empty()
                            && guard.latest_mute_all.is_none()
                        {
                            break;
                        }
                        let cmds: Vec<AudioCommand> = guard.pending.drain().map(|(_, v)| v).collect();
                        let mute_all_req = guard.latest_mute_all.take();
                        (cmds, mute_all_req)
                    };
                    for cmd in cmds {
                        if let Some(ref tx) = cmd.guest_tx {
                            let vol_key = (cmd.qemu_pid, cmd.volume.min(100));
                            if last_guest_vol.get(&cmd.instance_id) != Some(&vol_key) {
                                match tx.send_command(&android_volume_cmd(cmd.volume)) {
                                    Ok(()) => {
                                        last_guest_vol.insert(cmd.instance_id.clone(), vol_key);
                                    }
                                    Err(err) => {
                                        debug!(?err, instance = %cmd.instance_id, "failed to apply Android stream volume");
                                    }
                                }
                            }
                        }
                        if let Some(ref mut ctrl) = ctrl {
                            // Keep the host PipeWire stream at unity gain so loudness is controlled
                            // inside Android rather than double-attenuated on the host.
                            if host_unity_pid.get(&cmd.instance_id) != Some(&cmd.qemu_pid) {
                                match ctrl.set_volume_checked(
                                    &cmd.instance_id,
                                    100,
                                    cmd.qemu_pid,
                                    Some(&cmd.hint),
                                ) {
                                    Ok(true) => {
                                        host_unity_pid.insert(cmd.instance_id.clone(), cmd.qemu_pid);
                                    }
                                    Ok(false) => {}
                                    Err(err) => {
                                        debug!(?err, "failed to set host stream unity gain");
                                    }
                                }
                            }
                            if let Err(err) = ctrl.set_instance_muted(
                                &cmd.instance_id,
                                cmd.muted,
                                cmd.qemu_pid,
                                Some(&cmd.hint),
                            ) {
                                debug!(?err, "failed to apply stream mute");
                            }
                        }
                    }
                    if let Some((mute_all, all_instances)) = mute_all_req {
                        if let Some(ref mut ctrl) = ctrl {
                            if last_mute_all.as_ref()
                                != Some(&(mute_all, all_instances.clone()))
                            {
                                let refs: Vec<(InstanceId, Option<u32>, Option<&str>)> = all_instances
                                    .iter()
                                    .map(|(rid, pid)| (rid.clone(), *pid, None))
                                    .collect();
                                if let Err(err) = ctrl.set_mute_all(mute_all, &refs) {
                                    debug!(?err, "failed to apply coalesced mute_all");
                                } else {
                                    last_mute_all = Some((mute_all, all_instances));
                                }
                            }
                        }
                    }
                }
            })
        {
            warn!(?err, "failed to spawn qp-audio-ctl thread");
            return None;
        }
        Some(Self { state })
    }

    fn enqueue(&self, cmd: AudioCommand) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock();
        guard.latest_mute_all = Some((cmd.mute_all, cmd.all_instances.clone()));
        guard.pending.insert(cmd.instance_id.clone(), cmd);
        cv.notify_one();
    }

    fn shutdown(&self) {
        let (lock, cv) = &*self.state;
        let mut guard = lock.lock();
        guard.shutdown = true;
        cv.notify_all();
    }
}

pub type RgbaFrame = (u32, u32, Vec<u8>);
type LocaleListener = Box<dyn Fn(Locale) + Send + Sync + 'static>;

/// Cross-thread UI events drained on the GTK4 main loop.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum UiEvent {
    Toast {
        message: String,
        is_error: bool,
    },
    InstanceStateChanged {
        id: InstanceId,
        state: InstanceState,
    },
    PlayerStateChanged {
        id: InstanceId,
        state: PlayerState,
    },
    Provisioning {
        id: InstanceId,
        label: String,
        fraction: f32,
    },
    BootMilestone {
        id: InstanceId,
        milestone: BootMilestone,
    },
    BootFailed {
        id: InstanceId,
        reason: String,
    },
    AppsRefreshed {
        id: InstanceId,
        apps: Vec<AppEntry>,
    },
    InstallProgress(InstallProgress),
    NotificationAdded(NotificationItem),
    ScreenshotSaved(PathBuf),
    RecordingChanged {
        id: InstanceId,
        active: bool,
        path: Option<PathBuf>,
    },
    MacroStateChanged,
    SyncStateChanged,
    EcoStateChanged(EcoModeState),
    LocaleChanged(Locale),
    ThemeChanged(ThemeKind),
    OrientationChanged {
        id: InstanceId,
        width: u32,
        height: u32,
        orientation: OrientationMode,
    },
    ShakeTriggered {
        id: InstanceId,
    },
    RestartRequired {
        id: InstanceId,
    },
    ControlsSchemeChanged(ControlSchemeFile),
    OverlayVisibilityChanged(bool),
    OverlayOpacityChanged(f32),
    VolumeChanged {
        volume: u8,
        muted: bool,
        mute_all: bool,
    },
    PointerLockChanged(bool),
    ForegroundAppChanged {
        id: InstanceId,
        package: Option<String>,
        label: Option<String>,
        preloaded_scheme: Option<ControlSchemeFile>,
    },
    AppStopped {
        id: InstanceId,
        package: String,
    },
    ShortcutsChanged,
    AppIconReady {
        id: InstanceId,
        package: String,
        path: PathBuf,
    },
    OpenSettings,
    OpenSettingsTab(usize),
    OpenMultiInstance,
    OpenMacroManager,
    OpenSyncWindow,
    OpenControlsEditor,
    OpenControlsGuide,
    OpenLocationDialog,
    OpenMediaManager,
    OpenRecoveryDialog {
        id: InstanceId,
        reason: String,
    },
    ActiveInstanceChanged,
    RefreshInstances,
    AppInstalled {
        id: InstanceId,
        entry: AppEntry,
    },
    InstallFinished,
    RelaunchApp {
        instance_id: InstanceId,
        auto_start: bool,
    },
    QuitRequested,
    ShutdownComplete,
}

pub struct RecordingHandle {
    pub frame_tx: Sender<(u32, u32, Vec<u8>)>,
    pub stop_flag: Arc<AtomicBool>,
    pub started_at: Instant,
    pub output_path: PathBuf,
    pub thread: Option<JoinHandle<()>>,
}

pub struct RunningInstance {
    #[allow(dead_code)]
    pub id: InstanceId,
    pub runner: InstanceRunner,
    pub input_runtime: Option<InputRuntime>,
    pub input_handle: Option<InputHandle>,
    pub adb: Option<Arc<AdbClient>>,
    pub adb_port: Option<u16>,
    pub frame_mailbox: FrameMailbox,
    pub recording: Option<RecordingHandle>,
    pub latest_rgba: Arc<Mutex<Option<RgbaFrame>>>,
    pub parked_frame: Option<(gdk4::Texture, bool)>,
    parked_tabs: Vec<AppEntry>,
    pub foreground_pkg: Option<String>,
    pub boot_completed: bool,
    pub graphics_ready_notified: bool,
    pub poll_stop: Arc<AtomicBool>,
    pub lifecycle_thread: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
pub struct AppStateInner {
    pub paths: AppPaths,
    pub global: GlobalSettings,
    pub shortcuts: ShortcutConfig,
    pub instances: BTreeMap<InstanceId, InstanceSettings>,
    pub instance_states: HashMap<InstanceId, InstanceState>,
    pub provisioning: HashMap<InstanceId, String>,
    pub player_states: HashMap<InstanceId, PlayerState>,
    pub apps_by_instance: HashMap<InstanceId, Vec<AppEntry>>,
    pub notifications: Vec<NotificationItem>,
    pub notification_mute: NotificationMute,
    pub notification_snoozed_until: Option<i64>,
    pub active_instance_id: InstanceId,
    pub host_caps: HostCapabilities,
    pub host_refresh_hz: Option<u32>,
    pub selected_gpu: Option<GpuInfo>,
    pub ports: PortAllocator,
    pub installer: Arc<PackageInstaller>,
    pub scheme_store: SchemeStore,
    pub macro_library: MacroLibrary,
    pub sync_registry: Arc<Mutex<SyncRegistry>>,
    pub eco_controller: EcoController,
    pub location_store: LocationStore,
    pub audio_worker: Option<AudioWorkerHandle>,
    pub clipboard_guard: ClipboardSyncGuard,
    pub running: HashMap<InstanceId, RunningInstance>,
    pub starting: HashSet<InstanceId>,
    pub stopping: HashSet<InstanceId>,
    pub pending_recording_joins: Vec<JoinHandle<()>>,
    pub active_scheme_file: ControlSchemeFile,
    fallback_scheme: ControlScheme,
    pub has_active_app_profile: bool,
    pub active_app_tabs: Vec<AppEntry>,
    pub active_tab_pkg: Option<String>,
    pub install_progress: Option<InstallProgress>,
    pub controls_enabled: bool,
    pub overlay_visible: bool,
    pub overlay_opacity: f32,
    pub volume: u8,
    pub muted: bool,
    pub mute_all: bool,
    pub always_on_top: bool,
    pub sidebar_expanded: bool,
    pub pointer_locked: bool,
    pub boot_dismissed: bool,
    pub uninstall_mode: bool,
    pub controls_editor_open: bool,
    pub guide_drawer_open: bool,
    pub screen_locked: bool,
    pub fullscreen: bool,
    pub force_setup: bool,
    pub start_manager: bool,
    pub pending_launch_pkg: Option<String>,
    pub recently_closed_pkg: Option<(String, Instant)>,
    pub latest_screenshot_path: Option<PathBuf>,
    pub ui_tx: Sender<UiEvent>,
    pub ui_rx: Receiver<UiEvent>,
    pub dirty_instance_persist: bool,
    pub dirty_global_persist: bool,
    locale_listeners: Vec<LocaleListener>,
}

pub type AppState = Arc<Mutex<AppStateInner>>;

pub fn load_global_settings(paths: &AppPaths) -> Result<GlobalSettings, String> {
    let file = paths.settings_file();
    if !file.is_file() {
        return Ok(GlobalSettings::default());
    }
    load_toml(&file).map_err(|e| e.to_string())
}

pub fn save_global_settings(paths: &AppPaths, global: &GlobalSettings) -> Result<(), String> {
    save_toml(&paths.settings_file(), global).map_err(|e| e.to_string())
}

pub fn load_shortcuts(paths: &AppPaths) -> Result<ShortcutConfig, String> {
    let file = paths.shortcuts_file();
    if !file.is_file() {
        return Ok(ShortcutConfig::default());
    }
    load_json(&file).map_err(|e| e.to_string())
}

#[allow(dead_code)]
pub fn save_shortcuts(paths: &AppPaths, shortcuts: &ShortcutConfig) -> Result<(), String> {
    save_json(&paths.shortcuts_file(), shortcuts).map_err(|e| e.to_string())
}

pub fn load_instance_settings(
    paths: &AppPaths,
    id: &InstanceId,
) -> Result<InstanceSettings, String> {
    let file = paths.instance_config_file(id);
    let mut inst: InstanceSettings = load_toml(&file).map_err(|e| e.to_string())?;
    if inst.android_api_level == 37 {
        inst.device_profile.preset_id = inst.resolved_preset().id.to_string();
        use qp_core::models::AbiMode;
        if matches!(inst.abi_mode, AbiMode::Auto | AbiMode::Arm) {
            inst.abi_mode = AbiMode::Auto64;
        }
    }
    // Preserve legacy configs that stored fps_cap > 240 before the ultra-high tier existed.
    if inst.high_fps_enabled
        && inst.fps_cap > qp_core::config::MAX_HIGH_FPS
        && !inst.ultra_high_fps_enabled
    {
        inst.ultra_high_fps_enabled = true;
    }
    Ok(inst)
}

pub fn save_instance_settings(
    paths: &AppPaths,
    settings: &InstanceSettings,
) -> Result<(), String> {
    paths
        .ensure_instance_dirs(&settings.instance_id)
        .map_err(|e| e.to_string())?;
    save_toml(&paths.instance_config_file(&settings.instance_id), settings)
        .map_err(|e| e.to_string())
}

fn detect_physical_core_count(fallback_logical: u32) -> u32 {
    let Ok(entries) = std::fs::read_dir("/sys/devices/system/cpu") else {
        return fallback_logical;
    };
    let mut unique = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_s) = name.to_str() else {
            continue;
        };
        if !name_s.starts_with("cpu")
            || name_s.len() <= 3
            || !name_s[3..].bytes().all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let sib_path = entry.path().join("topology/thread_siblings_list");
        if let Ok(raw) = std::fs::read_to_string(sib_path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                unique.insert(trimmed.to_string());
            }
        }
    }
    if unique.is_empty() {
        fallback_logical
    } else {
        unique.len() as u32
    }
}

pub fn ensure_default_instance(paths: &AppPaths) -> Result<InstanceSettings, String> {
    let default_id = InstanceId::default_instance();
    paths
        .ensure_instance_dirs(&default_id)
        .map_err(|e| e.to_string())?;
    let cfg = paths.instance_config_file(&default_id);
    if cfg.is_file() {
        return load_instance_settings(paths, &default_id);
    }
    let host_cpus = qp_qemu::logical_cpu_count().max(1);
    let physical_cores = detect_physical_core_count(host_cpus);
    let host_ram_mb = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|txt| {
            txt.lines().find_map(|line| {
                let rest = line.strip_prefix("MemTotal:")?;
                let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
                Some(kb / 1024)
            })
        })
        .unwrap_or(8_192);
    let inst = InstanceSettings::recommended_for_topology(physical_cores, host_cpus, host_ram_mb);
    save_instance_settings(paths, &inst)?;
    Ok(inst)
}

impl AppStateInner {
    pub fn init(requested_instance: Option<InstanceId>) -> Result<Self, String> {
        let paths = AppPaths::from_xdg().map_err(|e| e.to_string())?;
        paths.ensure_dirs().map_err(|e| e.to_string())?;

        let mut global = load_global_settings(&paths).unwrap_or_else(|e| {
            warn!("failed to load global settings, using defaults: {e}");
            GlobalSettings::default()
        });
        // Honor system locale on very first run if settings file does not exist yet.
        if !paths.settings_file().is_file() {
            if let Ok(lang) = std::env::var("LC_ALL")
                .or_else(|_| std::env::var("LC_MESSAGES"))
                .or_else(|_| std::env::var("LANG"))
            {
                let detected = Locale::from_tag(&lang);
                global.locale = detected.bcp47().to_string();
            }
        }

        let shortcuts = load_shortcuts(&paths).unwrap_or_else(|e| {
            warn!("failed to load shortcuts, using defaults: {e}");
            ShortcutConfig::default()
        });

        let default_inst = ensure_default_instance(&paths)?;
        let mut instances = BTreeMap::new();
        let mut instance_states = HashMap::new();
        let mut player_states = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(paths.instances_config_dir()) {
            for entry in entries.flatten() {
                if !entry.path().is_dir() {
                    continue;
                }
                let file_name = entry.file_name();
                let Some(id_str) = file_name.to_str() else {
                    continue;
                };
                let Ok(id) = InstanceId::new(id_str) else {
                    continue;
                };
                match load_instance_settings(&paths, &id) {
                    Ok(mut inst) => {
                        if inst.adb.enabled && inst.adb.ephemeral_until_restart {
                            inst.adb.enabled = false;
                            if let Err(err) = save_instance_settings(&paths, &inst) {
                                warn!(instance = %id, ?err, "failed to persist ephemeral ADB reset on startup");
                            }
                        }
                        instance_states.insert(id.clone(), InstanceState::Stopped);
                        player_states.insert(id.clone(), PlayerState::Stopped);
                        instances.insert(id, inst);
                    }
                    Err(e) => {
                        warn!(instance = %id, "failed to load instance config: {e}");
                    }
                }
            }
        }
        if instances.is_empty() {
            instance_states.insert(default_inst.instance_id.clone(), InstanceState::Stopped);
            player_states.insert(default_inst.instance_id.clone(), PlayerState::Stopped);
            instances.insert(default_inst.instance_id.clone(), default_inst);
        }

        let active_instance_id = requested_instance.unwrap_or_default();
        // A stale shortcut must never boot a different profile.
        let active_inst_snapshot = instances
            .get(&active_instance_id)
            .cloned()
            .ok_or_else(|| format!("instance '{active_instance_id}' not found"))?;

        let host_caps = probe_host_capabilities();
        let selected_gpu =
            select_gpu(&host_caps.gpus, active_inst_snapshot.graphics.prefer_dedicated_gpu)
                .cloned();

        let scheme_store = SchemeStore::from_paths(&paths);
        // Never bind a saved "default" scheme onto Android Home/Launcher at startup;
        // controls remain hidden and passthrough until an app with a scheme enters foreground.
        let active_scheme_file = empty_passthrough_scheme_file("default");
        let fallback_scheme = active_scheme_file
            .active_scheme()
            .cloned()
            .expect("empty passthrough scheme has one entry");
        let has_active_app_profile = false;

        let mut macro_library = MacroLibrary::from_paths(&paths);
        if let Err(e) = macro_library.load_all() {
            warn!("failed to load macro library: {e}");
        }

        let location_store = LocationStore::load(paths.locations_file()).unwrap_or_else(|e| {
            warn!("failed to load saved locations: {e}");
            LocationStore::default()
        });
        let notifications: Vec<NotificationItem> =
            load_json(&paths.config_dir.join("notifications.json")).unwrap_or_default();

        let audio_worker = AudioWorkerHandle::spawn();

        let mut eco_controller = EcoController::from_state(global.eco_mode);
        for inst in instances.values() {
            eco_controller.register_instance(
                inst.instance_id.clone(),
                inst.fps_cap,
                inst.audio.muted,
            );
        }

        let (ui_tx, ui_rx) = unbounded();
        let overlay_visible = active_inst_snapshot.overlay_visible;
        let overlay_opacity = active_inst_snapshot.overlay_opacity;
        let controls_enabled = active_inst_snapshot.game_controls_enabled;
        let volume = active_inst_snapshot.audio.volume;
        let muted = active_inst_snapshot.audio.muted;
        let mute_all = global.manager.mute_all;
        let always_on_top = active_inst_snapshot.pin_to_top;

        Ok(Self {
            paths,
            global,
            shortcuts,
            instances,
            instance_states,
            provisioning: HashMap::new(),
            player_states,
            apps_by_instance: HashMap::new(),
            notifications,
            notification_mute: NotificationMute::NotMuted,
            notification_snoozed_until: None,
            active_instance_id,
            host_caps,
            host_refresh_hz: None,
            selected_gpu,
            ports: PortAllocator::new(),
            installer: Arc::new(PackageInstaller::new()),
            scheme_store,
            macro_library,
            sync_registry: SyncRegistry::new(),
            eco_controller,
            location_store,
            audio_worker,
            clipboard_guard: ClipboardSyncGuard::new(CLIPBOARD_DEDUP_WINDOW),
            running: HashMap::new(),
            starting: HashSet::new(),
            stopping: HashSet::new(),
            pending_recording_joins: Vec::new(),
            active_scheme_file,
            fallback_scheme,
            has_active_app_profile,
            active_app_tabs: Vec::new(),
            active_tab_pkg: None,
            install_progress: None,
            controls_enabled,
            overlay_visible,
            overlay_opacity,
            volume,
            muted,
            mute_all,
            always_on_top,
            sidebar_expanded: true,
            pointer_locked: false,
            boot_dismissed: false,
            uninstall_mode: false,
            controls_editor_open: false,
            guide_drawer_open: false,
            screen_locked: false,
            fullscreen: false,
            force_setup: false,
            start_manager: false,
            pending_launch_pkg: None,
            recently_closed_pkg: None,
            latest_screenshot_path: None,
            ui_tx,
            ui_rx,
            dirty_instance_persist: false,
            dirty_global_persist: false,
            locale_listeners: Vec::new(),
        })
    }

    pub fn locale(&self) -> Locale {
        Locale::from_tag(&self.global.locale)
    }

    pub fn tr(&self, key: &str) -> &'static str {
        tr(self.locale(), key)
    }

    pub fn tr_fmt(&self, key: &str, args: &[(&str, &str)]) -> String {
        tr_fmt(self.locale(), key, args)
    }

    pub fn active_instance(&self) -> &InstanceSettings {
        self.instances
            .get(&self.active_instance_id)
            .or_else(|| self.instances.values().next())
            .expect("at least one instance always exists")
    }

    pub fn active_instance_mut(&mut self) -> &mut InstanceSettings {
        let id = self.active_instance_id.clone();
        self.instances
            .get_mut(&id)
            .expect("active instance exists in map")
    }

    /// Select the player target without starting or stopping any VM.
    pub fn activate_instance(&mut self, id: &InstanceId) {
        if id == &self.active_instance_id {
            return;
        }
        let Some(inst) = self.instances.get(id).cloned() else {
            self.toast(format!("instance '{id}' not found"), true);
            return;
        };
        self.flush_deferred_persist();
        if let Some(run) = self.running.get_mut(&self.active_instance_id) {
            if let Some(handle) = &run.input_handle {
                let _ = handle.send(HostInputEvent::FocusChanged(false));
            }
            run.parked_tabs = std::mem::take(&mut self.active_app_tabs);
        }

        self.active_instance_id = id.clone();
        self.reselect_gpu();
        self.active_app_tabs = self
            .running
            .get_mut(id)
            .map(|r| std::mem::take(&mut r.parked_tabs))
            .unwrap_or_default();
        self.active_tab_pkg = None;
        self.recently_closed_pkg = None;
        self.pending_launch_pkg = None;
        self.uninstall_mode = false;
        self.pointer_locked = false;
        self.volume = inst.audio.volume;
        self.muted = inst.audio.muted;
        self.controls_enabled = inst.game_controls_enabled;
        self.overlay_visible = inst.overlay_visible;
        self.overlay_opacity = inst.overlay_opacity;
        self.always_on_top = inst.pin_to_top;
        if let Some(handle) = self.active_input_handle() {
            let bypass = !self.controls_enabled || self.controls_editor_open || self.screen_locked;
            let _ = handle.send(HostInputEvent::SetBypass(bypass));
            let _ = handle.set_overlay_opacity(self.overlay_opacity);
        }

        self.emit(UiEvent::RefreshInstances);
        self.emit(UiEvent::OrientationChanged {
            id: id.clone(),
            width: inst.display.width,
            height: inst.display.height,
            orientation: inst.display.orientation,
        });
        self.emit(UiEvent::ActiveInstanceChanged);
        self.emit(UiEvent::VolumeChanged {
            volume: self.volume,
            muted: self.muted,
            mute_all: self.mute_all,
        });
        self.emit(UiEvent::OverlayVisibilityChanged(self.overlay_visible));
        self.emit(UiEvent::OverlayOpacityChanged(self.overlay_opacity));
        self.apply_preloaded_scheme(empty_passthrough_scheme_file("default"), false);
        // The guest may have changed apps while it was in the background.
        if let Some(package) = self.running.get(id).and_then(|r| r.foreground_pkg.clone()) {
            self.emit(UiEvent::ForegroundAppChanged {
                id: id.clone(),
                package: Some(package),
                label: None,
                preloaded_scheme: None,
            });
        }
        info!(instance = %id, "switched active instance");
    }

    pub fn active_scheme(&self) -> &ControlScheme {
        self.active_scheme_file
            .active_scheme()
            .or_else(|| self.active_scheme_file.schemes.first())
            .unwrap_or(&self.fallback_scheme)
    }

    pub fn reselect_gpu(&mut self) {
        let prefer = self
            .instances
            .get(&self.active_instance_id)
            .map(|inst| inst.graphics.prefer_dedicated_gpu)
            .unwrap_or(self.global.prefer_dedicated_gpu);
        self.selected_gpu = select_gpu(&self.host_caps.gpus, prefer).cloned();
    }

    pub fn is_instance_busy(&self, id: &InstanceId) -> bool {
        self.starting.contains(id) || self.stopping.contains(id)
    }

    pub fn active_eco_frame_interval(&self) -> Option<Duration> {
        self.eco_controller.frame_interval(&self.active_instance_id)
    }

    /// Persists the current Eco Mode state, broadcasts `EcoStateChanged`, and pushes effective
    /// mute state to the async audio worker for every running instance.
    pub fn apply_eco_state(&mut self) {
        let eco_state = self.eco_controller.to_state();
        self.global.eco_mode = eco_state;
        self.persist_global();
        if let Some(ref worker) = self.audio_worker {
            let all_instances: Vec<(InstanceId, Option<u32>)> = self
                .running
                .iter()
                .map(|(rid, r)| (rid.clone(), Some(r.runner.pid())))
                .collect();
            for (rid, run) in &self.running {
                let effective_muted = self
                    .eco_controller
                    .effective_caps(rid)
                    .map(|c| c.muted)
                    .unwrap_or(self.muted);
                let vol = self
                    .instances
                    .get(rid)
                    .map(|i| i.audio.volume)
                    .unwrap_or(self.volume);
                worker.enqueue(AudioCommand {
                    instance_id: rid.clone(),
                    volume: vol,
                    muted: effective_muted,
                    mute_all: self.mute_all,
                    qemu_pid: Some(run.runner.pid()),
                    hint: format!("QemuPlay-{rid}"),
                    all_instances: all_instances.clone(),
                    guest_tx: Some(run.runner.guest_cmd_sender()),
                });
            }
        }
        self.emit(UiEvent::EcoStateChanged(eco_state));
    }

    pub fn is_provisioned(&self) -> bool {
        self.is_provisioned_for(self.active_instance().android_api_level)
    }

    pub fn is_provisioned_for(&self, api_level: u32) -> bool {
        if api_level == 37 {
            return qp_qemu::provision::a17_runtime_ready(&self.paths);
        }
        let runtime = self.paths.runtime_cache_dir();
        let system_efs = runtime.join("system.efs");
        let gki_bz = resolve_kernel_bzimage(&self.paths);
        let initrd = runtime.join("initrd-gki61.img");
        system_efs.is_file() && gki_bz.is_file() && initrd.is_file()
    }

    pub fn is_instance_first_boot(&self, id: &InstanceId) -> bool {
        if self
            .instances
            .get(id)
            .is_some_and(|inst| inst.first_boot_completed)
        {
            return false;
        }
        use std::os::unix::fs::MetadataExt;
        let userdata = self.paths.instance_userdata_file(id);
        match std::fs::metadata(userdata) {
            Ok(meta) => meta.blocks().saturating_mul(512) <= 128 * 1024 * 1024,
            Err(_) => true,
        }
    }

    pub fn emit(&self, ev: UiEvent) {
        if let Err(e) = self.ui_tx.send(ev) {
            warn!("failed to enqueue UI event: {e}");
        }
    }

    pub fn toast(&self, msg: impl Into<String>, is_error: bool) {
        self.emit(UiEvent::Toast {
            message: msg.into(),
            is_error,
        });
    }

    pub fn persist_global(&self) {
        if let Err(e) = save_global_settings(&self.paths, &self.global) {
            error!("failed to save global settings: {e}");
        }
    }

    #[allow(dead_code)]
    pub fn persist_shortcuts(&self) {
        if let Err(e) = save_shortcuts(&self.paths, &self.shortcuts) {
            error!("failed to save shortcuts: {e}");
        } else {
            self.emit(UiEvent::ShortcutsChanged);
        }
    }

    pub fn persist_instance(&self, inst: &InstanceSettings) {
        if let Err(e) = save_instance_settings(&self.paths, inst) {
            error!(
                instance = %inst.instance_id,
                "failed to save instance settings: {e}"
            );
        }
    }

    pub fn persist_notifications(&self) {
        let p = self.paths.config_dir.join("notifications.json");
        if let Err(e) = save_json(&p, &self.notifications) {
            error!("failed to save notifications: {e}");
        }
    }

    #[allow(dead_code)]
    pub fn register_locale_listener(&mut self, cb: impl Fn(Locale) + Send + Sync + 'static) {
        self.locale_listeners.push(Box::new(cb));
    }

    pub fn notify_locale_changed(&self, locale: Locale) {
        for cb in &self.locale_listeners {
            cb(locale);
        }
    }

    pub fn build_launch_spec(&self, inst: &InstanceSettings, adb_port: Option<u16>) -> VmLaunchSpec {
        let runtime = self.paths.runtime_cache_dir();
        let a17 = inst.android_api_level == 37;
        let (system_efs, kernel, initrd, teto_overlay) = if a17 {
            (
                self.paths.a17_system(),
                resolve_a17_kernel_bzimage(&self.paths),
                self.paths.a17_initrd(),
                self.paths.a17_bridge(),
            )
        } else {
            (
                runtime.join("system.efs"),
                resolve_kernel_bzimage(&self.paths),
                runtime.join("initrd-gki61.img"),
                runtime.join(TETO_OVERLAY_FILENAME),
            )
        };
        let iso = self
            .paths
            .images_dir()
            .join(qp_qemu::provision::BLISS16_ISO.filename);

        let enable_cpu_pm = qp_qemu::can_enable_cpu_pm(inst.vcpu_count.max(1) as usize)
            && !self.eco_controller.is_global_enabled();
        let gpu = select_gpu(&self.host_caps.gpus, inst.graphics.prefer_dedicated_gpu)
            .cloned()
            .or_else(|| self.selected_gpu.clone());
        VmLaunchSpec {
            settings: inst.clone(),
            paths: self.paths.clone(),
            gpu,
            userdata_path: self.paths.instance_userdata_file(&inst.instance_id),
            system_efs: system_efs.is_file().then_some(system_efs),
            iso_fallback: (!a17 && iso.is_file()).then_some(iso),
            gapps_image: a17.then(|| self.paths.a17_gapps()),
            kernel_path: kernel.is_file().then_some(kernel),
            initrd_path: initrd.is_file().then_some(initrd),
            teto_overlay: teto_overlay.is_file().then_some(teto_overlay),
            audio_device: AudioDeviceKind::VirtioSound,
            adb_enabled: inst.adb.enabled && adb_port.is_some(),
            adb_port: adb_port.unwrap_or(inst.adb.host_port),
            host_refresh_hz: self.host_refresh_hz,
            enable_cpu_pm,
            extra_cmdline: Vec::new(),
        }
    }

    /// Starts an instance asynchronously off the GTK4 main thread.
    pub fn start_instance_async(state: AppState, id: InstanceId) {
        let prep = {
            let mut st = state.lock();
            if st.running.contains_key(&id)
                || st.starting.contains(&id)
                || st.stopping.contains(&id)
                || matches!(
                    st.instance_states.get(&id),
                    Some(InstanceState::Creating | InstanceState::Deleting)
                )
            {
                return;
            }
            let Some(inst) = st.instances.get(&id).cloned() else {
                st.toast(format!("instance '{id}' not found"), true);
                return;
            };
            let adb_port = if inst.adb.enabled {
                match st
                    .ports
                    .allocate_tcp(Some(&id), inst.adb.host_port, DEFAULT_FORWARD_SCAN_RANGE)
                {
                    Ok(port) => Some(port),
                    Err(e) => {
                        st.toast(e.to_string(), true);
                        return;
                    }
                }
            } else {
                None
            };
            let (pending_launch, scheme) = if id == st.active_instance_id {
                st.boot_dismissed = false;
                (st.pending_launch_pkg.take(), st.active_scheme_file.clone())
            } else {
                (None, empty_passthrough_scheme_file("default"))
            };
            st.starting.insert(id.clone());
            st.instance_states.insert(id.clone(), InstanceState::Running);
            st.player_states.insert(id.clone(), PlayerState::Starting);
            st.emit(UiEvent::PlayerStateChanged {
                id: id.clone(),
                state: PlayerState::Starting,
            });
            (
                inst,
                adb_port,
                st.paths.clone(),
                scheme,
                st.scheme_store.clone(),
                Arc::clone(&st.sync_registry),
                st.ui_tx.clone(),
                pending_launch,
            )
        };

        let (
            inst,
            adb_port,
            paths,
            active_scheme_file,
            scheme_store,
            sync_registry,
            ui_tx,
            pending_launch,
        ) = prep;

        let id_thr = id.clone();
        let state_bg = Arc::clone(&state);
        if let Err(err) = thread::Builder::new()
            .name(format!("qp-start-{id_thr}"))
            .spawn(move || {
                qp_qemu::reset_host_thread_affinity();
                let fail_start = |reason: String| {
                    let mut st = state_bg.lock();
                    st.starting.remove(&id_thr);
                    st.stopping.remove(&id_thr);
                    st.provisioning.remove(&id_thr);
                    if let Some(port) = adb_port {
                        st.ports.release(qp_guest::PortProtocol::Tcp, port);
                    }
                    st.instance_states.insert(id_thr.clone(), InstanceState::Stopped);
                    st.player_states.insert(id_thr.clone(), PlayerState::Error);
                    st.emit(UiEvent::InstanceStateChanged {
                        id: id_thr.clone(),
                        state: InstanceState::Stopped,
                    });
                    st.emit(UiEvent::PlayerStateChanged {
                        id: id_thr.clone(),
                        state: PlayerState::Error,
                    });
                    st.emit(UiEvent::Toast {
                        message: reason.clone(),
                        is_error: true,
                    });
                    st.emit(UiEvent::BootFailed {
                        id: id_thr.clone(),
                        reason,
                    });
                };

                if let Err(e) = paths.ensure_instance_dirs(&id_thr) {
                    fail_start(e.to_string());
                    return;
                }
                let _ = std::fs::create_dir_all(paths.cache_dir.join("shaders"));

                let userdata_path = paths.instance_userdata_file(&id_thr);
                if !userdata_path.is_file() {
                    info!(path = %userdata_path.display(), "creating sparse ext4 userdata image");
                    if let Err(e) = create_sparse_userdata(&userdata_path, DEFAULT_USERDATA_SIZE_GB) {
                        fail_start(e.to_string());
                        return;
                    }
                }

                let adb_client = adb_port.and_then(|port| match AdbClient::discover(port) {
                    Ok(client) => Some(Arc::new(client)),
                    Err(err) => {
                        warn!(?err, port, "adb client unavailable");
                        None
                    }
                });
                let adb_probe = adb_client.as_ref().map(|c| AdbBootProbe {
                    adb_path: c.adb_path().to_path_buf(),
                    host_port: c.port(),
                });

                let a17 = inst.android_api_level == 37;
                // The wizard may have provisioned only the other OS.
                if a17 || !state_bg.lock().is_provisioned_for(inst.android_api_level) {
                    let mut last_update = Instant::now() - Duration::from_secs(1);
                    let mut progress = |p: qp_qemu::provision::ProvisionProgress| {
                        if p.stage == ProvisionStage::Completed ||
                            (p.stage == ProvisionStage::Downloading && last_update.elapsed() < Duration::from_millis(150)) {
                            return;
                        }
                        last_update = Instant::now();
                        let mut st = state_bg.lock();
                        let status = match p.stage {
                            ProvisionStage::Downloading | ProvisionStage::VerifyingCache => InstanceState::Downloading,
                            _ => InstanceState::Installing,
                        };
                        st.instance_states.insert(id_thr.clone(), status);
                        let label = if a17 {
                            crate::setup_wizard::a17_progress_label(st.locale(), &p)
                        } else {
                            let key = if status == InstanceState::Downloading {
                                "mim.status_downloading"
                            } else {
                                "mim.status_installing"
                            };
                            format!("{} · {:.0}%", st.tr(key), p.fraction * 100.0)
                        };
                        st.provisioning.insert(id_thr.clone(), label.clone());
                        st.emit(UiEvent::Provisioning {
                            id: id_thr.clone(),
                            label,
                            fraction: p.fraction,
                        });
                    };
                    let result = if a17 {
                        ensure_a17_runtime(&paths, &mut progress)
                    } else {
                        qp_qemu::provision::ensure_a13_runtime(
                            &paths,
                            &InitrdPatchConfig::default(),
                            &mut progress,
                        )
                    };
                    if let Err(err) = result {
                        fail_start(err.to_string());
                        return;
                    }
                } else {
                    match ensure_initrd_current(&paths, &InitrdPatchConfig::default()) {
                        Ok(true) => info!("rebuilt initrd-gki61.img to latest schema before launch"),
                        Ok(false) => {}
                        Err(err) => warn!(
                            ?err,
                            "failed to refresh initrd-gki61.img schema; continuing with existing image"
                        ),
                    }

                    if let Err(err) = ensure_teto_overlay(&paths, &mut |_| {}) {
                        warn!(
                            ?err,
                            "failed to prepare dual ARM translation overlay; falling back to stock NDK translation"
                        );
                    }
                }
                state_bg.lock().provisioning.remove(&id_thr);
                let cancelled = || {
                    let mut st = state_bg.lock();
                    if !st.stopping.remove(&id_thr) {
                        return false;
                    }
                    st.starting.remove(&id_thr);
                    if let Some(port) = adb_port {
                        st.ports.release(qp_guest::PortProtocol::Tcp, port);
                    }
                    st.instance_states.insert(id_thr.clone(), InstanceState::Stopped);
                    st.player_states.insert(id_thr.clone(), PlayerState::Stopped);
                    st.emit(UiEvent::InstanceStateChanged {
                        id: id_thr.clone(),
                        state: InstanceState::Stopped,
                    });
                    st.emit(UiEvent::PlayerStateChanged {
                        id: id_thr.clone(),
                        state: PlayerState::Stopped,
                    });
                    true
                };
                if cancelled() {
                    return;
                }
                // Files may have appeared during provisioning, especially on the first launch.
                let spec = state_bg.lock().build_launch_spec(&inst, adb_port);

                let frame_mailbox = FrameMailbox::new();
                let (event_tx, event_rx) = unbounded();

                let mut runner = match InstanceRunner::start(&spec, frame_mailbox.clone(), event_tx, adb_probe) {
                    Ok(r) => r,
                    Err(err) => {
                        fail_start(err.to_string());
                        return;
                    }
                };

                if state_bg.lock().stopping.contains(&id_thr) {
                    runner.stop();
                    cancelled();
                    return;
                }

                let viewport = ViewportGeometry {
                    guest_width: inst.display.width,
                    guest_height: inst.display.height,
                    surface_x: 0.0,
                    surface_y: 0.0,
                    surface_width: inst.display.width as f64,
                    surface_height: inst.display.height as f64,
                    orientation: GuestOrientation::from_mode(inst.display.orientation),
                    ..ViewportGeometry::default()
                };

                let mut input_rt_cfg =
                    InputRuntimeConfig::new(id_thr.clone(), active_scheme_file, viewport);
                let vcpu_count_for_input = inst.vcpu_count.max(1) as usize;
                input_rt_cfg.scheme_store = Some(scheme_store.clone());
                input_rt_cfg.max_touch_slots = runner.max_slots().max(1) as usize;
                input_rt_cfg.subpixel_touch = resolve_qemu_binary(&paths).1;
                input_rt_cfg.sync_registry = Some(sync_registry);
                input_rt_cfg.on_thread_start = Some(Box::new(move || {
                    qp_qemu::apply_host_thread_tuning_role(
                        vcpu_count_for_input,
                        qp_qemu::HostThreadRole::Support,
                        true,
                    );
                }));

                let (input_runtime, input_handle) = match runner.input_sender() {
                    Some(sender) => match InputRuntime::spawn(input_rt_cfg, sender) {
                        Ok(rt) => {
                            let h = rt.handle();
                            (Some(rt), Some(h))
                        }
                        Err(err) => {
                            warn!(?err, "failed to spawn input runtime thread");
                            (None, None)
                        }
                    },
                    None => {
                        warn!("display client did not expose an input sender");
                        (None, None)
                    }
                };

                if let Some(ref handle) = input_handle {
                    let _ = handle.set_overlay_opacity(inst.overlay_opacity);
                    if !inst.game_controls_enabled {
                        let _ = handle.send(HostInputEvent::SetBypass(true));
                    }
                }

                let poll_stop = Arc::new(AtomicBool::new(false));
                let latest_rgba = Arc::new(Mutex::new(None));
                let inst_id_ev = id_thr.clone();
                let paths_ev = paths.clone();
                let adb_ev = adb_client.clone();
                let poll_stop_ev = Arc::clone(&poll_stop);
                let input_handle_poller = input_handle.clone();
                let cmd_tx_ev = runner.guest_cmd_sender();
                let scheme_store_ev = scheme_store;
                let ui_tx_ev = ui_tx.clone();

                let state_bg_boot = Arc::clone(&state_bg);
                let audio_worker_boot = state_bg.lock().audio_worker.clone();
                let lifecycle_thread = thread::Builder::new()
                    .name(format!("qp-ui-lifecycle-{id_thr}"))
                    .spawn(move || {
                        let mut boot_tasks_started = false;
                        let mut poller_handle: Option<JoinHandle<()>> = None;
                        let serial_fg_active = Arc::new(AtomicBool::new(false));
                        while let Ok(ev) = event_rx.recv() {
                            match ev {
                                LifecycleEvent::StateChanged(ps) => {
                                    let _ = ui_tx_ev.send(UiEvent::PlayerStateChanged {
                                        id: inst_id_ev.clone(),
                                        state: ps,
                                    });
                                    if matches!(ps, PlayerState::Running) {
                                        let _ = ui_tx_ev.send(UiEvent::InstanceStateChanged {
                                            id: inst_id_ev.clone(),
                                            state: InstanceState::Running,
                                        });
                                    } else if matches!(ps, PlayerState::Stopped | PlayerState::Error) {
                                        let _ = ui_tx_ev.send(UiEvent::InstanceStateChanged {
                                            id: inst_id_ev.clone(),
                                            state: InstanceState::Stopped,
                                        });
                                    }
                                }
                                LifecycleEvent::Milestone(milestone) => {
                                    let _ = ui_tx_ev.send(UiEvent::BootMilestone {
                                        id: inst_id_ev.clone(),
                                        milestone,
                                    });
                                    if milestone == BootMilestone::BootCompleted && !boot_tasks_started {
                                        boot_tasks_started = true;
                                        if let Some(adb) = adb_ev.clone() {
                                            match spawn_post_boot_worker(PostBootWorkerArgs {
                                                id: inst_id_ev.clone(),
                                                adb,
                                                paths: paths_ev.clone(),
                                                scheme_store: scheme_store_ev.clone(),
                                                ui_tx: ui_tx_ev.clone(),
                                                poll_stop: Arc::clone(&poll_stop_ev),
                                                serial_fg_active: Arc::clone(&serial_fg_active),
                                                pending_launch: pending_launch.clone(),
                                                input_handle: input_handle_poller.clone(),
                                            }) {
                                                Ok(h) => poller_handle = Some(h),
                                                Err(err) => {
                                                    warn!(?err, "failed to spawn post-boot worker");
                                                }
                                            }
                                        } else if let Some(pkg) = pending_launch.clone() {
                                            if qp_guest::validate_package_id(&pkg).is_ok() {
                                                let tx = cmd_tx_ev.clone();
                                                let _ = thread::Builder::new()
                                                    .name(format!("qp-launch-{inst_id_ev}"))
                                                    .spawn(move || {
                                                        // Give qp_fg_watch --serial-rx a moment to open the virtio-serial control port.
                                                        thread::sleep(Duration::from_secs(2));
                                                        if let Err(err) = tx.send_command(&format!("QP_CMD:LAUNCH:{pkg}")) {
                                                            warn!(?err, package_id = %pkg, "failed to auto-launch app over ctrl");
                                                        }
                                                    });
                                            }
                                        }
                                        // Cover slider moves made before qp_fg_watch opened ctrl.sock
                                        // (guest serial RX can drop early commands during boot).
                                        let st_ref = Arc::clone(&state_bg_boot);
                                        let id_vol = inst_id_ev.clone();
                                        let tx_vol = cmd_tx_ev.clone();
                                        let worker_opt = audio_worker_boot.clone();
                                        let _ = thread::Builder::new()
                                            .name(format!("qp-vol-sync-{inst_id_ev}"))
                                            .spawn(move || {
                                                thread::sleep(Duration::from_secs(2));
                                                let prepared = {
                                                    let st = st_ref.lock();
                                                    st.running.get(&id_vol).and_then(|run| {
                                                        st.instances.get(&id_vol).map(|inst| {
                                                            let muted = st
                                                                .eco_controller
                                                                .effective_caps(&id_vol)
                                                                .map(|c| c.muted)
                                                                .unwrap_or(inst.audio.muted);
                                                            let all = st
                                                                .running
                                                                .iter()
                                                                .map(|(rid, r)| {
                                                                    (rid.clone(), Some(r.runner.pid()))
                                                                })
                                                                .collect();
                                                            (
                                                                inst.audio.volume,
                                                                muted,
                                                                st.mute_all,
                                                                run.runner.pid(),
                                                                all,
                                                                run.runner.guest_cmd_sender(),
                                                            )
                                                        })
                                                    })
                                                };
                                                let Some((vol, muted, mute_all, pid, all_instances, guest_tx)) = prepared else {
                                                    return;
                                                };
                                                if let Err(err) =
                                                    tx_vol.send_command(&android_volume_cmd(vol))
                                                {
                                                    debug!(?err, "failed to sync post-boot Android volume");
                                                }
                                                if let Some(worker) = worker_opt {
                                                    let hint = format!("QemuPlay-{id_vol}");
                                                    worker.enqueue(AudioCommand {
                                                        instance_id: id_vol,
                                                        volume: vol,
                                                        muted,
                                                        mute_all,
                                                        qemu_pid: Some(pid),
                                                        hint,
                                                        all_instances,
                                                        guest_tx: Some(guest_tx),
                                                    });
                                                }
                                            });
                                    }
                                }
                                LifecycleEvent::Crashed {
                                    exit_code,
                                    signal,
                                    serial_tail,
                                } => {
                                    let reason = format!(
                                        "exit={exit_code:?} signal={signal:?}\n{}",
                                        serial_tail
                                            .lines()
                                            .rev()
                                            .take(12)
                                            .collect::<Vec<_>>()
                                            .into_iter()
                                            .rev()
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    );
                                    let _ = ui_tx_ev.send(UiEvent::BootFailed {
                                        id: inst_id_ev.clone(),
                                        reason,
                                    });
                                    break;
                                }
                                LifecycleEvent::ForegroundAppChanged { package, label } => {
                                    serial_fg_active.store(true, Ordering::Release);
                                    let preloaded = load_optional_scheme_file(&scheme_store_ev, &package);
                                    if let Some(ref handle) = input_handle_poller {
                                        let _ = handle.set_scheme_async(preloaded.clone());
                                    }
                                    let _ = ui_tx_ev.send(UiEvent::ForegroundAppChanged {
                                        id: inst_id_ev.clone(),
                                        package: Some(package),
                                        label,
                                        preloaded_scheme: Some(preloaded),
                                    });
                                }
                                LifecycleEvent::AppIconReceived { package, data } => {
                                    let icon_path = paths_ev.app_icon_file(&package);
                                    match write_atomic(&icon_path, &data) {
                                        Ok(()) => {
                                            let _ = ui_tx_ev.send(UiEvent::AppIconReady {
                                                id: inst_id_ev.clone(),
                                                package,
                                                path: icon_path,
                                            });
                                        }
                                        Err(err) => {
                                            warn!(?err, package, "failed to save guest app icon");
                                        }
                                    }
                                }
                                LifecycleEvent::AppStopped(package) => {
                                    debug!(package, "guest confirmed app force-stop");
                                    let _ = ui_tx_ev.send(UiEvent::AppStopped {
                                        id: inst_id_ev.clone(),
                                        package,
                                    });
                                }
                                LifecycleEvent::ImeStateChanged(active) => {
                                    if let Some(ref handle) = input_handle_poller {
                                        let _ = handle.send(HostInputEvent::ImeActive(active));
                                    }
                                }
                                LifecycleEvent::Stopped => break,
                            }
                        }
                        poll_stop_ev.store(true, Ordering::SeqCst);
                        if let Some(h) = poller_handle {
                            let _ = h.join();
                        }
                    })
                    .ok();

                let mut st = state_bg.lock();
                st.starting.remove(&id_thr);
                st.eco_controller
                    .register_instance(id_thr.clone(), inst.fps_cap, inst.audio.muted);
                st.instance_states.insert(id_thr.clone(), InstanceState::Running);
                st.player_states.insert(id_thr.clone(), PlayerState::Starting);
                st.running.insert(
                    id_thr.clone(),
                    RunningInstance {
                        id: id_thr.clone(),
                        runner,
                        input_runtime,
                        input_handle,
                        adb: adb_client,
                        adb_port,
                        frame_mailbox,
                        recording: None,
                        latest_rgba,
                        parked_frame: None,
                        parked_tabs: Vec::new(),
                        foreground_pkg: None,
                        boot_completed: false,
                        graphics_ready_notified: false,
                        poll_stop,
                        lifecycle_thread,
                    },
                );
                if st.eco_controller.is_global_enabled() {
                    st.apply_eco_state();
                }
                st.emit(UiEvent::InstanceStateChanged {
                    id: id_thr.clone(),
                    state: InstanceState::Running,
                });
                st.emit(UiEvent::PlayerStateChanged {
                    id: id_thr.clone(),
                    state: PlayerState::Starting,
                });
                info!(instance = %id_thr, "instance started");
            })
        {
            let mut st = state.lock();
            st.starting.remove(&id);
            if let Some(port) = adb_port {
                st.ports.release(qp_guest::PortProtocol::Tcp, port);
            }
            st.toast(err.to_string(), true);
        }
    }

    /// Stops a single instance asynchronously off the GTK4 main thread and runs `after` once stopped.
    pub fn stop_instance_async(
        state: AppState,
        id: InstanceId,
        after: Option<Box<dyn FnOnce() + Send>>,
    ) {
        let taken = {
            let mut st = state.lock();
            st.flush_deferred_persist();
            if st.stopping.contains(&id) {
                return;
            }
            // Enforce ephemeral ADB flag on stop whether running or already stopped.
            let reset_adb = st
                .instances
                .get_mut(&id)
                .and_then(|inst| {
                    if inst.adb.enabled && inst.adb.ephemeral_until_restart {
                        inst.adb.enabled = false;
                        Some(inst.clone())
                    } else {
                        None
                    }
                });
            if let Some(clone) = reset_adb {
                st.persist_instance(&clone);
            }

            let Some(mut run) = st.running.remove(&id) else {
                if st.starting.contains(&id) {
                    st.stopping.insert(id);
                    return;
                }
                drop(st);
                if let Some(cb) = after {
                    let _ = thread::Builder::new()
                        .name(format!("qp-after-{id}"))
                        .spawn(cb);
                }
                return;
            };
            info!(instance = %id, "stopping instance asynchronously");
            st.stopping.insert(id.clone());
            run.poll_stop.store(true, Ordering::SeqCst);
            if let Some(rec) = run.recording.take() {
                if let Some(jh) = finish_recording_handle(rec, id.clone(), st.ui_tx.clone()) {
                    st.push_recording_join(jh);
                }
            }
            st.eco_controller.unregister_instance(&id);
            st.player_states.insert(id.clone(), PlayerState::ShuttingDown);
            st.emit(UiEvent::PlayerStateChanged {
                id: id.clone(),
                state: PlayerState::ShuttingDown,
            });
            run
        };

        let id_thr = id.clone();
        let state_bg = Arc::clone(&state);
        let taken_slot = Arc::new(Mutex::new(Some(taken)));
        let after_slot = Arc::new(Mutex::new(after));
        let taken_bg = Arc::clone(&taken_slot);
        let after_bg = Arc::clone(&after_slot);
        if let Err(err) = thread::Builder::new()
            .name(format!("qp-stop-{id_thr}"))
            .spawn(move || {
                let Some(taken) = taken_bg.lock().take() else {
                    return;
                };
                let adb_port = taken.adb_port;
                Self::stop_running_instances_blocking(vec![taken]);
                {
                    let mut st = state_bg.lock();
                    st.stopping.remove(&id_thr);
                    if let Some(port) = adb_port {
                        st.ports.release(qp_guest::PortProtocol::Tcp, port);
                    }
                    st.instance_states.insert(id_thr.clone(), InstanceState::Stopped);
                    st.player_states.insert(id_thr.clone(), PlayerState::Stopped);
                    if id_thr == st.active_instance_id {
                        st.pointer_locked = false;
                        st.active_app_tabs.clear();
                        st.active_tab_pkg = None;
                        st.emit(UiEvent::PointerLockChanged(false));
                    }
                    st.emit(UiEvent::InstanceStateChanged {
                        id: id_thr.clone(),
                        state: InstanceState::Stopped,
                    });
                    st.emit(UiEvent::PlayerStateChanged {
                        id: id_thr.clone(),
                        state: PlayerState::Stopped,
                    });
                    st.emit(UiEvent::RefreshInstances);
                }
                if let Some(cb) = after_bg.lock().take() {
                    cb();
                }
            })
        {
            warn!(?err, "failed to spawn qp-stop thread; stopping inline");
            if let Some(taken) = taken_slot.lock().take() {
                let adb_port = taken.adb_port;
                Self::stop_running_instances_blocking(vec![taken]);
                let mut st = state.lock();
                if let Some(port) = adb_port {
                    st.ports.release(qp_guest::PortProtocol::Tcp, port);
                }
                st.stopping.remove(&id);
                st.instance_states.insert(id.clone(), InstanceState::Stopped);
                st.player_states.insert(id.clone(), PlayerState::Stopped);
                st.emit(UiEvent::InstanceStateChanged {
                    id: id.clone(),
                    state: InstanceState::Stopped,
                });
                st.emit(UiEvent::PlayerStateChanged {
                    id,
                    state: PlayerState::Stopped,
                });
            }
            if let Some(cb) = after_slot.lock().take() {
                cb();
            }
        }
    }

    pub fn restart_instance_async(state: AppState, id: InstanceId) {
        let st_after = Arc::clone(&state);
        let id_after = id.clone();
        Self::stop_instance_async(
            state,
            id,
            Some(Box::new(move || {
                Self::start_instance_async(st_after, id_after);
            })),
        );
    }

    fn push_recording_join(&mut self, jh: JoinHandle<()>) {
        self.pending_recording_joins.retain(|h| !h.is_finished());
        self.pending_recording_joins.push(jh);
    }

    pub fn drain_recording_joins_bounded(&mut self, timeout: Duration) {
        let handles = std::mem::take(&mut self.pending_recording_joins);
        let deadline = Instant::now() + timeout;
        for h in handles {
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                warn!("recording finalizer still running past exit timeout");
            }
        }
    }

    pub fn flush_deferred_persist(&mut self) {
        if self.dirty_instance_persist {
            self.dirty_instance_persist = false;
            let clone = self.active_instance().clone();
            self.persist_instance(&clone);
        }
        if self.dirty_global_persist {
            self.dirty_global_persist = false;
            self.persist_global();
        }
    }

    pub fn stop_instance(&mut self, id: &InstanceId) {
        self.flush_deferred_persist();
        let Some(mut run) = self.running.remove(id) else {
            return;
        };
        info!(instance = %id, "stopping instance");
        run.poll_stop.store(true, Ordering::SeqCst);
        if let Some(rec) = run.recording.take() {
            if let Some(jh) = finish_recording_handle(rec, id.clone(), self.ui_tx.clone()) {
                self.push_recording_join(jh);
            }
        }
        let reset_adb = self.instances.get_mut(id).and_then(|inst| {
            if inst.adb.enabled && inst.adb.ephemeral_until_restart {
                inst.adb.enabled = false;
                Some(inst.clone())
            } else {
                None
            }
        });
        if let Some(clone) = reset_adb {
            self.persist_instance(&clone);
        }
        // Drop input runtime before QEMU so held touch contacts emit clean UP events.
        run.input_handle = None;
        if let Some(rt) = run.input_runtime.take() {
            rt.shutdown();
        }
        run.runner.stop();
        if let Some(h) = run.lifecycle_thread.take() {
            let _ = h.join();
        }
        if let Some(port) = run.adb_port {
            self.ports.release(qp_guest::PortProtocol::Tcp, port);
        }
        self.eco_controller.unregister_instance(id);
        self.instance_states.insert(id.clone(), InstanceState::Stopped);
        self.player_states.insert(id.clone(), PlayerState::Stopped);
        if *id == self.active_instance_id {
            self.pointer_locked = false;
            self.active_app_tabs.clear();
            self.active_tab_pkg = None;
            self.emit(UiEvent::PointerLockChanged(false));
        }
        self.emit(UiEvent::InstanceStateChanged {
            id: id.clone(),
            state: InstanceState::Stopped,
        });
        self.emit(UiEvent::PlayerStateChanged {
            id: id.clone(),
            state: PlayerState::Stopped,
        });
    }

    pub fn take_all_running(&mut self) -> Vec<RunningInstance> {
        self.flush_deferred_persist();
        let ids: Vec<InstanceId> = self.running.keys().cloned().collect();
        let mut taken = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut run) = self.running.remove(&id) {
                info!(instance = %id, "taking running instance for shutdown");
                run.poll_stop.store(true, Ordering::SeqCst);
                if let Some(rec) = run.recording.take() {
                    if let Some(jh) = finish_recording_handle(rec, id.clone(), self.ui_tx.clone()) {
                        self.push_recording_join(jh);
                    }
                }
                let reset_adb = self.instances.get_mut(&id).and_then(|inst| {
                    if inst.adb.enabled && inst.adb.ephemeral_until_restart {
                        inst.adb.enabled = false;
                        Some(inst.clone())
                    } else {
                        None
                    }
                });
                if let Some(clone) = reset_adb {
                    self.persist_instance(&clone);
                }
                if let Some(port) = run.adb_port {
                    self.ports.release(qp_guest::PortProtocol::Tcp, port);
                }
                self.eco_controller.unregister_instance(&id);
                self.instance_states.insert(id.clone(), InstanceState::Stopped);
                self.player_states.insert(id.clone(), PlayerState::Stopped);
                taken.push(run);
            }
        }
        self.pointer_locked = false;
        self.emit(UiEvent::PointerLockChanged(false));
        taken
    }

    pub fn stop_running_instances_blocking(instances: Vec<RunningInstance>) {
        if instances.is_empty() {
            return;
        }
        let stop_one = |mut run: RunningInstance| {
            // Drop input runtime before QEMU so held touch contacts emit clean UP events.
            run.input_handle = None;
            if let Some(rt) = run.input_runtime.take() {
                rt.shutdown();
            }
            run.runner.stop();
            if let Some(h) = run.lifecycle_thread.take() {
                let _ = h.join();
            }
        };
        if instances.len() == 1 {
            if let Some(one) = instances.into_iter().next() {
                stop_one(one);
            }
            return;
        }
        let handles: Vec<JoinHandle<()>> = instances
            .into_iter()
            .map(|run| thread::spawn(move || stop_one(run)))
            .collect();
        for h in handles {
            let _ = h.join();
        }
    }

    pub fn stop_all_running(&mut self) {
        for starting_id in self.starting.iter().cloned().collect::<Vec<_>>() {
            self.stopping.insert(starting_id);
        }
        let taken = self.take_all_running();
        Self::stop_running_instances_blocking(taken);
        self.drain_recording_joins_bounded(RECORDING_EXIT_JOIN_TIMEOUT);
        if let Some(ref worker) = self.audio_worker {
            worker.shutdown();
        }
    }

    pub fn install_package_async(&self, path: PathBuf) {
        let adb = self.active_adb();
        let xfer_sock = self
            .running
            .get(&self.active_instance_id)
            .map(|r| r.runner.xfer_sock_path().to_path_buf());
        if adb.is_none()
            && xfer_sock.is_none()
            && self.active_instance().android_version().supports_arm32()
        {
            self.toast(self.tr("install.err_guest_not_ready"), true);
            return;
        }
        if self.installer.is_busy() {
            self.toast(self.tr("install.err_busy"), true);
            return;
        }
        let abis = if self.active_instance().android_version().supports_arm32() {
            qp_guest::installer::ANDROID13_ABIS
        } else {
            qp_guest::installer::ANDROID17_ABIS
        };
        let installer = Arc::clone(&self.installer);
        let ui_tx = self.ui_tx.clone();
        let paths = self.paths.clone();
        let id = self.active_instance_id.clone();
        let locale = self.locale();

        thread::Builder::new()
            .name("qp-pkg-install".to_string())
            .spawn(move || {
                let (ptx, prx) = unbounded::<InstallProgress>();
                let ui_tx_prog = ui_tx.clone();
                let prog_thread = thread::spawn(move || {
                    while let Ok(p) = prx.recv() {
                        let _ = ui_tx_prog.send(UiEvent::InstallProgress(p));
                    }
                });

                let res = installer.install_with_fallback(
                    adb.as_deref(),
                    &path,
                    abis,
                    None,
                    Some(&ptx),
                    |apks, obbs, prog_cb| {
                        let Some(ref sock) = xfer_sock else {
                            return Err("guest_not_ready".to_string());
                        };
                        let obb_args: Vec<(PathBuf, String, String)> = obbs
                            .iter()
                            .map(|o| {
                                (
                                    o.local_path.clone(),
                                    o.package_name.clone(),
                                    o.filename.clone(),
                                )
                            })
                            .collect();
                        qp_qemu::install_via_xfer(sock, apks, &obb_args, prog_cb)
                    },
                );
                drop(ptx);
                let _ = prog_thread.join();
                let _ = ui_tx.send(UiEvent::InstallFinished);

                match res {
                    Ok(ok) => {
                        let app_name = ok
                            .display_name
                            .clone()
                            .or_else(|| ok.package_name.clone())
                            .unwrap_or_else(|| {
                                path.file_stem()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("app")
                                    .to_string()
                            });
                        let _ = ui_tx.send(UiEvent::Toast {
                            message: tr_fmt(locale, "install.success_toast", &[("app", &app_name)]),
                            is_error: false,
                        });
                        if let Some(apps) =
                            adb.and_then(|client| list_installed_apps(&client, &paths, false).ok())
                        {
                            let _ = ui_tx.send(UiEvent::AppsRefreshed { id, apps });
                        } else if let Some(pkg) = ok.package_name {
                            let icon_path = ok.icon_png.and_then(|bytes| {
                                let dst = paths.app_icon_file(&pkg);
                                if let Some(parent) = dst.parent() {
                                    let _ = std::fs::create_dir_all(parent);
                                }
                                std::fs::write(&dst, bytes).ok().map(|()| dst)
                            });
                            let entry = AppEntry {
                                package_id: pkg,
                                label: app_name,
                                version_name: String::new(),
                                version_code: 0,
                                launch_activity: None,
                                is_system: false,
                                icon_path,
                                install_state: qp_core::models::AppInstallState::Installed,
                                has_notification: false,
                                requires_gles3: false,
                            };
                            let _ = ui_tx.send(UiEvent::AppInstalled { id, entry });
                        }
                    }
                    Err(err) => {
                        warn!(?err, path = %path.display(), "package install failed");
                        let _ = ui_tx.send(UiEvent::Toast {
                            message: tr(locale, err.i18n_key()).to_string(),
                            is_error: true,
                        });
                    }
                }
            })
            .ok();
    }

    pub fn take_screenshot(&self, rgba_fallback: Option<(u32, u32, Vec<u8>)>) {
        let output_dir = self
            .global
            .media_folder_path
            .clone()
            .unwrap_or_else(|| self.paths.screenshots_dir());
        let format = self.global.screenshot_format;
        let quality = self.global.screenshot_jpeg_quality;
        let app_name = self
            .active_tab_pkg
            .as_deref()
            .unwrap_or("QemuPlay")
            .to_string();
        let adb = self.active_adb();
        let cached_rgba = rgba_fallback.or_else(|| {
            self.running
                .get(&self.active_instance_id)
                .and_then(|r| r.latest_rgba.lock().clone())
        });
        let ui_tx = self.ui_tx.clone();
        let locale = self.locale();

        thread::Builder::new()
            .name("qp-screenshot".to_string())
            .spawn(move || {
                let saved = if let Some((w, h, rgba)) = cached_rgba {
                    save_screenshot_rgba_named(w, h, &rgba, &output_dir, &app_name, format, quality)
                } else if let Some(adb_client) = adb {
                    match adb_client.screencap_png(Duration::from_secs(10)) {
                        Ok(png_bytes) => {
                            let dir_res = std::fs::create_dir_all(&output_dir);
                            if let Err(err) = dir_res {
                                Err(qp_guest::GuestError::ImageEncodeFailed {
                                    detail: err.to_string(),
                                })
                            } else {
                                let stamp = chrono::Local::now().format("%Y.%m.%d_%H.%M.%S");
                                let dest = output_dir.join(format!("QemuPlay_Screenshot_{stamp}.png"));
                                match std::fs::write(&dest, png_bytes) {
                                    Ok(()) => Ok(dest),
                                    Err(err) => Err(qp_guest::GuestError::ImageEncodeFailed {
                                        detail: err.to_string(),
                                    }),
                                }
                            }
                        }
                        Err(err) => Err(err),
                    }
                } else {
                    Err(qp_guest::GuestError::GuestNotReady)
                };

                match saved {
                    Ok(path) => {
                        let _ = ui_tx.send(UiEvent::ScreenshotSaved(path));
                    }
                    Err(err) => {
                        warn!(?err, "screenshot failed");
                        let _ = ui_tx.send(UiEvent::Toast {
                            message: tr(locale, err.i18n_key()).to_string(),
                            is_error: true,
                        });
                    }
                }
            })
            .ok();
    }

    pub fn is_recording(&self) -> bool {
        self.running
            .get(&self.active_instance_id)
            .is_some_and(|r| r.recording.is_some())
    }

    pub fn recording_elapsed(&self) -> Option<Duration> {
        self.running
            .get(&self.active_instance_id)
            .and_then(|r| r.recording.as_ref().map(|h| h.started_at.elapsed()))
    }

    #[allow(dead_code)]
    pub fn recording_frame_tx(&self) -> Option<Sender<RgbaFrame>> {
        self.running
            .get(&self.active_instance_id)
            .and_then(|r| r.recording.as_ref().map(|h| h.frame_tx.clone()))
    }

    pub fn toggle_recording(&mut self) {
        let id = self.active_instance_id.clone();
        let locale = self.locale();
        let inst = match self.instances.get(&id) {
            Some(i) => i.clone(),
            None => return,
        };
        let output_dir = self
            .global
            .media_folder_path
            .clone()
            .unwrap_or_else(|| self.paths.recordings_dir());
        let app_name = self
            .active_tab_pkg
            .as_deref()
            .unwrap_or("QemuPlay")
            .to_string();
        let ui_tx = self.ui_tx.clone();

        if !self.running.contains_key(&id) {
            self.toast(tr(locale, "install.err_guest_not_ready"), true);
            return;
        }
        let existing = self
            .running
            .get_mut(&id)
            .and_then(|run| run.recording.take());
        if let Some(handle) = existing {
            if let Some(jh) = finish_recording_handle(handle, id, ui_tx) {
                self.push_recording_join(jh);
            }
            return;
        }
        let Some(run) = self.running.get_mut(&id) else {
            return;
        };

        let rec_w = inst.display.width.max(320);
        let rec_h = inst.display.height.max(240);
        let cfg = RecordingConfig {
            width: rec_w,
            height: rec_h,
            fps: inst.fps_cap.clamp(15, 60),
            output_dir,
            app_name,
            container: RecordingContainer::Mp4,
            bitrate_kbps: 8_000,
            capture_audio: false,
            audio_source: None,
        };

        let rec_res: Result<ScreenRecorder, Box<qp_guest::GuestError>> = match thread::Builder::new()
            .name(format!("qp-rec-start-{id}"))
            .spawn(move || {
                qp_qemu::reset_host_thread_affinity();
                ScreenRecorder::start(cfg).map_err(Box::new)
            }) {
            Ok(h) => match h.join() {
                Ok(res) => res,
                Err(_) => Err(Box::new(qp_guest::GuestError::RecorderFailed {
                    detail: "recording thread panicked".to_string(),
                })),
            },
            Err(err) => Err(Box::new(qp_guest::GuestError::RecorderFailed {
                detail: err.to_string(),
            })),
        };
        let mut recorder = match rec_res {
            Ok(rec) => rec,
            Err(err) => {
                warn!(?err, "failed to start screen recording");
                self.toast(tr(locale, err.i18n_key()), true);
                return;
            }
        };

        let output_path = recorder.output_path().to_path_buf();
        let (frame_tx, frame_rx) = bounded::<(u32, u32, Vec<u8>)>(RECORDING_CHANNEL_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);
        let id_rec = id.clone();
        let path_rec = output_path.clone();

        let thread = thread::Builder::new()
            .name(format!("qp-rec-{id}"))
            .spawn(move || {
                qp_qemu::reset_host_thread_affinity();
                while !stop_worker.load(Ordering::Relaxed) {
                    match frame_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok((w, h, rgba)) => {
                            if w != rec_w || h != rec_h {
                                debug!(w, h, rec_w, rec_h, "skipping mismatched recording frame");
                                continue;
                            }
                            if let Err(err) = recorder.push_frame_rgba(&rgba) {
                                warn!(?err, "recording frame push failed");
                                let _ = ui_tx.send(UiEvent::Toast {
                                    message: tr(locale, err.i18n_key()).to_string(),
                                    is_error: true,
                                });
                                break;
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
                match recorder.stop() {
                    Ok(path) => {
                        let _ = ui_tx.send(UiEvent::Toast {
                            message: format!("{}: {}", tr(locale, "media.record_saved"), path.display()),
                            is_error: false,
                        });
                    }
                    Err(err) => {
                        warn!(?err, "recording finalize failed");
                        let _ = ui_tx.send(UiEvent::Toast {
                            message: tr(locale, err.i18n_key()).to_string(),
                            is_error: true,
                        });
                    }
                }
                let _ = ui_tx.send(UiEvent::RecordingChanged {
                    id: id_rec,
                    active: false,
                    path: Some(path_rec),
                });
            })
            .ok();

        run.recording = Some(RecordingHandle {
            frame_tx,
            stop_flag,
            started_at: Instant::now(),
            output_path: output_path.clone(),
            thread,
        });

        self.emit(UiEvent::RecordingChanged {
            id,
            active: true,
            path: Some(output_path),
        });
    }

    pub fn apply_audio_profile(
        &self,
        id: &InstanceId,
        profile: qp_core::models::AudioProfile,
    ) {
        let path = self.paths.audio_profile_file(id);
        let Some(parent) = path.parent() else {
            return;
        };
        if let Err(err) = std::fs::create_dir_all(parent) {
            warn!(?err, path = %parent.display(), "failed to create audio profile dir");
            return;
        }
        let tmp = parent.join("audio_profile.tmp");
        let payload = format!("{}\n", profile.as_str());
        if let Err(err) = std::fs::write(&tmp, payload.as_bytes())
            .and_then(|()| std::fs::rename(&tmp, &path))
        {
            warn!(?err, path = %path.display(), "failed to update live audio profile");
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Sets Android `STREAM_MUSIC` volume (`0..=100`) on the active instance and persists it.
    /// Mute / mute-all stay applied to the host PipeWire sink input.
    pub fn apply_volume(&mut self, vol: u8, muted: bool, mute_all: bool) {
        self.apply_volume_inner(vol, muted, mute_all, true);
        if self.dirty_instance_persist || self.dirty_global_persist {
            self.flush_deferred_persist();
        }
    }

    pub fn apply_volume_live(&mut self, vol: u8, muted: bool, mute_all: bool) -> bool {
        self.apply_volume_inner(vol, muted, mute_all, false)
    }

    fn apply_volume_inner(
        &mut self,
        vol: u8,
        muted: bool,
        mute_all: bool,
        persist_now: bool,
    ) -> bool {
        let clamped = vol.min(100);
        if self.volume == clamped && self.muted == muted && self.mute_all == mute_all {
            return false;
        }
        self.volume = clamped;
        self.muted = muted;
        self.mute_all = mute_all;

        let id = self.active_instance_id.clone();
        let qemu_pid = self.running.get(&id).map(|r| r.runner.pid());
        let hint = format!("QemuPlay-{id}");

        let inst_clone = if let Some(inst) = self.instances.get_mut(&id) {
            inst.audio.volume = clamped;
            inst.audio.muted = muted;
            Some(inst.clone())
        } else {
            None
        };
        self.global.manager.mute_all = mute_all;

        if persist_now {
            if let Some(inst_clone) = inst_clone {
                self.dirty_instance_persist = false;
                self.persist_instance(&inst_clone);
            }
            self.dirty_global_persist = false;
            self.persist_global();
        } else {
            self.dirty_instance_persist = true;
            self.dirty_global_persist = true;
        }

        self.eco_controller.set_explicit_mute(&id, muted);
        let effective_muted = self
            .eco_controller
            .effective_caps(&id)
            .map(|c| c.muted)
            .unwrap_or(muted);

        let guest_tx = self.running.get(&id).map(|r| r.runner.guest_cmd_sender());
        if let Some(ref worker) = self.audio_worker {
            let all_instances: Vec<(InstanceId, Option<u32>)> = self
                .running
                .iter()
                .map(|(rid, r)| (rid.clone(), Some(r.runner.pid())))
                .collect();
            worker.enqueue(AudioCommand {
                instance_id: id,
                volume: clamped,
                muted: effective_muted,
                mute_all,
                qemu_pid,
                hint,
                all_instances,
                guest_tx,
            });
        } else if let Some(tx) = guest_tx {
            // Fallback when the coalescing worker could not start.
            let _ = thread::Builder::new()
                .name("qp-vol-fallback".to_string())
                .spawn(move || {
                    let _ = tx.send_command(&android_volume_cmd(clamped));
                });
        }

        self.emit(UiEvent::VolumeChanged {
            volume: clamped,
            muted,
            mute_all,
        });
        true
    }

    pub fn rotate_active(&mut self) {
        let id = self.active_instance_id.clone();
        let (new_w, new_h, new_mode) = {
            let inst = self.active_instance_mut();
            let swapped_w = inst.display.height;
            let swapped_h = inst.display.width;
            inst.display.width = swapped_w;
            inst.display.height = swapped_h;
            inst.display.orientation = match inst.display.orientation {
                OrientationMode::Landscape => OrientationMode::Portrait,
                OrientationMode::Portrait => OrientationMode::Landscape,
                OrientationMode::Custom => {
                    if swapped_w >= swapped_h {
                        OrientationMode::Landscape
                    } else {
                        OrientationMode::Portrait
                    }
                }
            };
            (swapped_w, swapped_h, inst.display.orientation)
        };
        let inst_clone = self.active_instance().clone();
        self.persist_instance(&inst_clone);

        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = swap_orientation(&adb) {
                    debug!(?err, "guest orientation swap skipped");
                }
            });
        }
        if let Some(handle) = self.active_input_handle() {
            let mut vp = handle.viewport();
            vp.orientation = GuestOrientation::from_mode(new_mode);
            let _ = handle.send(HostInputEvent::UpdateViewport(vp));
        }

        self.emit(UiEvent::OrientationChanged {
            id,
            width: new_w,
            height: new_h,
            orientation: new_mode,
        });
    }

    pub fn trigger_shake(&self) {
        let id = self.active_instance_id.clone();
        let landscape = self.active_instance().display.width >= self.active_instance().display.height;
        self.emit(UiEvent::ShakeTriggered { id });
        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = trigger_shake(&adb, landscape) {
                    debug!(?err, "guest shake broadcast failed");
                }
            });
        }
    }

    pub fn free_memory(&self) {
        let Some(adb) = self.active_adb() else {
            self.toast(self.tr("toast.memory_optimal"), false);
            return;
        };
        let ui_tx = self.ui_tx.clone();
        let locale = self.locale();
        thread::spawn(move || match free_guest_memory(&adb) {
            Ok(report) if report.reclaimed_mb > 0 => {
                let mb_str = report.reclaimed_mb.to_string();
                let _ = ui_tx.send(UiEvent::Toast {
                    message: tr_fmt(locale, "toast.memory_freed", &[("mb", &mb_str)]),
                    is_error: false,
                });
            }
            Ok(_) => {
                let _ = ui_tx.send(UiEvent::Toast {
                    message: tr(locale, "toast.memory_optimal").to_string(),
                    is_error: false,
                });
            }
            Err(err) => {
                warn!(?err, "free_guest_memory failed");
                let _ = ui_tx.send(UiEvent::Toast {
                    message: tr(locale, err.i18n_key()).to_string(),
                    is_error: true,
                });
            }
        });
    }

    pub fn nav_back(&self) {
        if let Some(h) = self.active_input_handle() {
            if h.send(HostInputEvent::NavBack).is_ok() {
                return;
            }
        }
        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = nav_back(&adb) {
                    debug!(?err, "nav_back via adb failed");
                }
            });
        }
    }

    pub fn nav_home(&self) {
        if let Some(h) = self.active_input_handle() {
            if h.send(HostInputEvent::NavHome).is_ok() {
                return;
            }
        }
        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = nav_home(&adb) {
                    debug!(?err, "nav_home via adb failed");
                }
            });
        }
    }

    pub fn nav_recent(&self) {
        if let Some(h) = self.active_input_handle() {
            if h.send(HostInputEvent::NavRecent).is_ok() {
                return;
            }
        }
        if let Some(run) = self.running.get(&self.active_instance_id) {
            let tx = run.runner.guest_cmd_sender();
            thread::spawn(move || {
                if let Err(err) = tx.send_command("QP_CMD:NAV:RECENTS") {
                    debug!(?err, "nav_recent via ctrl.sock failed");
                }
            });
            return;
        }
        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = nav_recents(&adb) {
                    debug!(?err, "nav_recent via adb failed");
                }
            });
        }
    }

    pub fn import_media_file(&self, path: PathBuf) {
        let shared_dir = self.paths.instance_shared_dir(&self.active_instance_id);
        let adb = self.active_adb();
        let ui_tx = self.ui_tx.clone();
        let locale = self.locale();

        thread::spawn(move || {
            let res = if let Some(adb_client) = adb {
                import_host_file(&adb_client, &shared_dir, &path).map(|_| ())
            } else {
                // Stage locally into the shared folder even while stopped.
                std::fs::create_dir_all(&shared_dir)
                    .and_then(|()| {
                        let fname = path
                            .file_name()
                            .unwrap_or_else(|| std::ffi::OsStr::new("imported"));
                        std::fs::copy(&path, shared_dir.join(fname)).map(|_| ())
                    })
                    .map_err(|e| qp_guest::GuestError::InvalidPath {
                        path: path.clone(),
                        reason: e.to_string(),
                    })
            };

            match res {
                Ok(()) => {
                    let _ = ui_tx.send(UiEvent::Toast {
                        message: tr_fmt(locale, "toast.imported_files", &[("count", "1")]),
                        is_error: false,
                    });
                }
                Err(err) => {
                    warn!(?err, path = %path.display(), "media import failed");
                    let _ = ui_tx.send(UiEvent::Toast {
                        message: tr(locale, err.i18n_key()).to_string(),
                        is_error: true,
                    });
                }
            }
        });
    }

    pub fn open_media_folder(&self) {
        let dir = self
            .global
            .media_folder_path
            .clone()
            .unwrap_or_else(|| self.paths.media_dir());
        if let Err(err) = open_media_folder(&dir) {
            warn!(?err, dir = %dir.display(), "failed to open media folder");
            self.toast(self.tr(err.i18n_key()), true);
        }
    }

    pub fn send_unicode_text_async(&self, text: String) {
        if let Some(run) = self.running.get(&self.active_instance_id) {
            let tx = run.runner.guest_cmd_sender();
            let ui = self.ui_tx.clone();
            thread::spawn(move || {
                if let Err(err) = tx.send_text(&text) {
                    warn!(?err, "unicode text send via ctrl.sock failed");
                    let _ = ui.send(UiEvent::Toast {
                        message: err.to_string(),
                        is_error: true,
                    });
                }
            });
        } else if let Some(adb) = self.active_adb() {
            let ui_tx = self.ui_tx.clone();
            let locale = self.locale();
            thread::spawn(move || {
                if let Err(err) = type_unicode_text(&adb, &text) {
                    warn!(?err, "unicode text send failed");
                    let _ = ui_tx.send(UiEvent::Toast {
                        message: tr(locale, err.i18n_key()).to_string(),
                        is_error: true,
                    });
                }
            });
        } else {
            self.toast(self.tr("install.err_runtime_unreachable"), true);
        }
    }

    pub fn launch_app_async(state: AppState, package_id: String, activity: Option<String>) {
        let (id, already_running, adb, cmd_tx, ui_tx, locale) = {
            let mut st = state.lock();
            if st
                .recently_closed_pkg
                .as_ref()
                .is_some_and(|(pkg, _)| pkg == &package_id)
            {
                st.recently_closed_pkg = None;
            }
            let id = st.active_instance_id.clone();
            let running = st.running.contains_key(&id);
            if !running {
                st.pending_launch_pkg = Some(package_id);
                drop(st);
                Self::start_instance_async(state, id);
                return;
            }
            let adb = st.active_adb();
            let cmd_tx = st.running.get(&id).map(|r| r.runner.guest_cmd_sender());
            st.load_scheme_for_package(&package_id);
            (id, running, adb, cmd_tx, st.ui_tx.clone(), st.locale())
        };
        let _ = (id, already_running);
        if let Some(adb) = adb {
            let pkg = package_id.clone();
            thread::spawn(move || {
                if let Err(err) = launch_app(&adb, &pkg, activity.as_deref()) {
                    warn!(?err, package_id = %pkg, "failed to launch guest app");
                    let _ = ui_tx.send(UiEvent::Toast {
                        message: tr(locale, err.i18n_key()).to_string(),
                        is_error: true,
                    });
                }
            });
        } else if let Some(cmd_tx) = cmd_tx {
            let pkg = package_id;
            thread::spawn(move || {
                if let Err(err) = cmd_tx.send_command(&format!("QP_CMD:LAUNCH:{pkg}")) {
                    warn!(?err, package_id = %pkg, "failed to launch guest app over ctrl");
                }
            });
        }
    }

    pub fn stop_app_async(&self, package_id: String) {
        if qp_guest::validate_package_id(&package_id).is_err() {
            return;
        }
        let cmd_tx = self
            .running
            .get(&self.active_instance_id)
            .map(|r| r.runner.guest_cmd_sender());
        let adb = self.active_adb();
        if cmd_tx.is_none() && adb.is_none() {
            return;
        }
        thread::spawn(move || {
            let serial_ok = cmd_tx
                .as_ref()
                .is_some_and(|tx| tx.send_command(&format!("QP_CMD:STOP:{package_id}")).is_ok());
            if !serial_ok {
                if let Some(adb) = adb {
                    if let Err(err) = stop_app(&adb, &package_id) {
                        debug!(?err, package_id = %package_id, "failed to stop guest app");
                    }
                } else {
                    debug!(package_id = %package_id, "failed to stop guest app over serial");
                }
            }
        });
    }

    pub fn uninstall_app_async(&self, package_id: String) {
        let Some(adb) = self.active_adb() else {
            self.toast(self.tr("install.err_guest_not_ready"), true);
            return;
        };
        let ui_tx = self.ui_tx.clone();
        let paths = self.paths.clone();
        let id = self.active_instance_id.clone();
        let locale = self.locale();
        let apps_dir = qp_guest::apps::default_applications_dir().ok();
        thread::spawn(move || {
            match uninstall_app(&adb, &package_id, false, Some(&paths), apps_dir.as_deref()) {
            Ok(()) => {
                if let Ok(apps) = list_installed_apps(&adb, &paths, false) {
                    let _ = ui_tx.send(UiEvent::AppsRefreshed { id, apps });
                }
            }
            Err(err) => {
                warn!(?err, package_id, "uninstall failed");
                let _ = ui_tx.send(UiEvent::Toast {
                    message: tr(locale, err.i18n_key()).to_string(),
                    is_error: true,
                });
            }
            }
        });
    }

    pub fn apply_preloaded_scheme(&mut self, file: ControlSchemeFile, send_to_input: bool) {
        let has_profile = file.active_scheme().is_some_and(|s| !s.controls.is_empty());
        self.active_scheme_file = file.clone();
        self.has_active_app_profile = has_profile;
        if send_to_input {
            if let Some(handle) = self.active_input_handle() {
                let _ = handle.set_scheme_async(file.clone());
            }
        }
        if !has_profile && self.pointer_locked {
            self.pointer_locked = false;
            self.emit(UiEvent::PointerLockChanged(false));
        }
        self.emit(UiEvent::ControlsSchemeChanged(file));
    }

    pub fn load_scheme_for_package(&mut self, package_id: &str) {
        let file = load_optional_scheme_file(&self.scheme_store, package_id);
        self.apply_preloaded_scheme(file, true);
    }

    pub fn save_active_scheme_file(&mut self, file: ControlSchemeFile) -> Result<(), String> {
        self.scheme_store
            .save_user_scheme(&file)
            .map_err(|e| e.to_string())?;
        self.has_active_app_profile = file.active_scheme().is_some_and(|s| !s.controls.is_empty());
        self.active_scheme_file = file.clone();
        if let Some(handle) = self.active_input_handle() {
            handle.set_scheme(file.clone()).map_err(|e| e.to_string())?;
        }
        self.emit(UiEvent::ControlsSchemeChanged(file));
        Ok(())
    }

    pub fn apply_builtin_preset(&mut self, preset_pkg: &str) -> Result<String, String> {
        let preset_res = load_builtin_profile(preset_pkg)
            .ok_or_else(|| format!("unknown preset '{preset_pkg}'"))?;
        let preset_file = preset_res.map_err(|e| e.to_string())?;
        let preset_scheme = preset_file
            .active_scheme()
            .or_else(|| preset_file.schemes.first())
            .cloned()
            .ok_or_else(|| format!("preset '{preset_pkg}' has no schemes"))?;

        let mut file = self.active_scheme_file.clone();
        let scheme_id = format!("preset_{}", preset_pkg.replace('.', "_"));
        let mut inserted = preset_scheme;
        inserted.id = scheme_id.clone();
        if let Some(existing) = file.schemes.iter_mut().find(|s| s.id == scheme_id) {
            *existing = inserted.clone();
        } else {
            // Avoid exceeding MAX_BOOKMARKED_SCHEMES when applying presets repeatedly.
            inserted.bookmarked = false;
            file.schemes.push(inserted.clone());
        }
        file.active_scheme_id = scheme_id;
        let label = inserted.name.clone();
        self.save_active_scheme_file(file)?;
        Ok(label)
    }

    pub fn set_overlay_visible(&mut self, visible: bool) {
        self.overlay_visible = visible;
        let inst = self.active_instance_mut();
        inst.overlay_visible = visible;
        let clone = inst.clone();
        self.persist_instance(&clone);
        self.emit(UiEvent::OverlayVisibilityChanged(visible));
    }

    pub fn set_overlay_opacity_live(&mut self, opacity: f32) -> bool {
        let clamped = quantize_opacity(opacity);
        if (self.overlay_opacity - clamped).abs() < 1e-4
            && (self.active_instance().overlay_opacity - clamped).abs() < 1e-4
        {
            return false;
        }
        self.overlay_opacity = clamped;
        self.active_instance_mut().overlay_opacity = clamped;
        self.dirty_instance_persist = true;
        if let Some(handle) = self.active_input_handle() {
            let _ = handle.set_overlay_opacity(clamped);
        }
        self.emit(UiEvent::OverlayOpacityChanged(clamped));
        true
    }

    pub fn set_controls_enabled(&mut self, enabled: bool) {
        self.controls_enabled = enabled;
        let inst = self.active_instance_mut();
        inst.game_controls_enabled = enabled;
        let clone = inst.clone();
        self.persist_instance(&clone);
        if let Some(handle) = self.active_input_handle() {
            let bypass = !enabled || self.controls_editor_open || self.screen_locked;
            let _ = handle.send(HostInputEvent::SetBypass(bypass));
        }
        let msg = if enabled {
            self.tr("toast.controls_enabled")
        } else {
            self.tr("toast.controls_disabled")
        };
        self.toast(msg, false);
    }

    pub fn set_controls_editor_open(&mut self, open: bool) {
        self.controls_editor_open = open;
        if let Some(handle) = self.active_input_handle() {
            let bypass = !self.controls_enabled || open || self.screen_locked;
            let _ = handle.send(HostInputEvent::SetBypass(bypass));
        }
    }

    pub fn reload_theme(&mut self, theme: ThemeKind) {
        self.global.theme = theme;
        self.persist_global();
        self.emit(UiEvent::ThemeChanged(theme));
    }

    pub fn set_locale(&mut self, locale: Locale) {
        self.global.locale = locale.bcp47().to_string();
        self.persist_global();
        self.notify_locale_changed(locale);
        self.emit(UiEvent::LocaleChanged(locale));
    }

    pub fn active_adb(&self) -> Option<Arc<AdbClient>> {
        self.running
            .get(&self.active_instance_id)
            .and_then(|r| r.adb.clone())
    }

    pub fn active_input_handle(&self) -> Option<InputHandle> {
        self.running
            .get(&self.active_instance_id)
            .and_then(|r| r.input_handle.clone())
    }

    pub fn active_instance_running(&self) -> bool {
        self.running.contains_key(&self.active_instance_id)
    }

    #[allow(dead_code)]
    pub fn add_instance_to_map(&mut self, inst: InstanceSettings) {
        self.persist_instance(&inst);
        self.instance_states
            .insert(inst.instance_id.clone(), InstanceState::Stopped);
        self.player_states
            .insert(inst.instance_id.clone(), PlayerState::Stopped);
        self.instances.insert(inst.instance_id.clone(), inst);
        self.emit(UiEvent::RefreshInstances);
    }

    #[allow(dead_code)]
    pub fn remove_instance_from_map(&mut self, id: &InstanceId) {
        if self.instance_states.get(id) != Some(&InstanceState::Stopped) {
            return;
        }
        self.stop_instance(id);
        self.instances.remove(id);
        self.instance_states.remove(id);
        self.player_states.remove(id);
        self.apps_by_instance.remove(id);
        let cfg_dir = self.paths.instance_config_dir(id);
        let data_dir = self.paths.instance_data_dir(id);
        if cfg_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&cfg_dir) {
                warn!("failed to remove instance config dir: {e}");
            }
        }
        if data_dir.exists() {
            if let Err(e) = std::fs::remove_dir_all(&data_dir) {
                warn!("failed to remove instance data dir: {e}");
            }
        }
        if self.active_instance_id == *id {
            if let Some(first) = self.instances.keys().next().cloned() {
                self.activate_instance(&first);
            }
        }
        self.emit(UiEvent::RefreshInstances);
    }

    pub fn log_info_active(&self) {
        info!(
            "QemuPlay active instance={} gpu={:?} provisioned={} kvm={}",
            self.active_instance_id,
            self.selected_gpu.as_ref().map(|g| &g.name),
            self.is_provisioned(),
            self.host_caps.kvm_accessible,
        );
    }
}

pub fn quantize_opacity(opacity: f32) -> f32 {
    if !opacity.is_finite() {
        return 0.0;
    }
    (opacity.clamp(0.0, 1.0) * 100.0).round() / 100.0
}

fn finish_recording_handle(
    mut rec: RecordingHandle,
    id: InstanceId,
    ui_tx: Sender<UiEvent>,
) -> Option<JoinHandle<()>> {
    rec.stop_flag.store(true, Ordering::SeqCst);
    let path = rec.output_path.clone();
    drop(rec.frame_tx);
    let handle = rec.thread.take();
    let _ = ui_tx.send(UiEvent::RecordingChanged {
        id,
        active: false,
        path: Some(path),
    });
    handle
}

fn load_optional_scheme_file(store: &SchemeStore, package_id: &str) -> ControlSchemeFile {
    match store.load_app_scheme_optional(package_id) {
        Ok(Some(file)) => file,
        Ok(None) => empty_passthrough_scheme_file(package_id),
        Err(err) => {
            warn!(?err, package_id, "failed to load scheme for app");
            empty_passthrough_scheme_file(package_id)
        }
    }
}

struct PostBootWorkerArgs {
    id: InstanceId,
    adb: Arc<AdbClient>,
    paths: AppPaths,
    scheme_store: SchemeStore,
    ui_tx: Sender<UiEvent>,
    poll_stop: Arc<AtomicBool>,
    serial_fg_active: Arc<AtomicBool>,
    pending_launch: Option<String>,
    input_handle: Option<InputHandle>,
}

fn spawn_post_boot_worker(args: PostBootWorkerArgs) -> std::io::Result<JoinHandle<()>> {
    let PostBootWorkerArgs {
        id,
        adb,
        paths,
        scheme_store,
        ui_tx,
        poll_stop,
        serial_fg_active,
        pending_launch,
        input_handle,
    } = args;
    thread::Builder::new()
        .name(format!("qp-guest-poll-{id}"))
        .spawn(move || {
            // Remove pre-bundled KernelSU userspace package once ADB is ready.
            match adb.remove_package_for_user("me.weishu.kernelsu", 0) {
                Ok(true) => info!(instance = %id, "removed pre-bundled me.weishu.kernelsu"),
                Ok(false) | Err(_) => {
                    if let Ok(out) = adb.shell(&["pm", "uninstall", "me.weishu.kernelsu"]) {
                        if out.contains("Success") {
                            info!(instance = %id, "removed me.weishu.kernelsu globally");
                        }
                    }
                }
            }
            // Keep guest awake so idle gaming VMs do not enter ACPI S3 black-screen suspend.
            // Refresh-rate bounds are set by qp_post_boot matched to the active fractional CVT mode.
            if let Err(err) = adb.shell(&[
                "sh",
                "-c",
                "settings put system screen_off_timeout 2147483647; svc power stayon true",
            ]) {
                debug!(?err, instance = %id, "guest wake settings update skipped");
            }

            if let Ok(apps) = list_installed_apps(&adb, &paths, false) {
                let _ = ui_tx.send(UiEvent::AppsRefreshed {
                    id: id.clone(),
                    apps,
                });
            }

            if let Some(pkg) = pending_launch {
                if let Err(err) = launch_app(&adb, &pkg, None) {
                    warn!(?err, package_id = %pkg, "failed to launch pending app");
                }
            }

            let mut last_pkg: Option<String> = None;
            let sleep_step = Duration::from_millis(250);
            let mut next_poll_at = Instant::now();
            while !poll_stop.load(Ordering::Relaxed) {
                // Exit ADB polling cleanly once the guest serial watcher takes over.
                if serial_fg_active.load(Ordering::Acquire) {
                    break;
                }
                if Instant::now() >= next_poll_at {
                    if let Ok(current) = adb.foreground_package_cancellable(&poll_stop) {
                        if current != last_pkg {
                            let preloaded = current
                                .as_deref()
                                .map(|pkg| load_optional_scheme_file(&scheme_store, pkg));
                            if let (Some(ref file), Some(ref handle)) = (&preloaded, &input_handle) {
                                let _ = handle.set_scheme_async(file.clone());
                            }
                            let _ = ui_tx.send(UiEvent::ForegroundAppChanged {
                                id: id.clone(),
                                package: current.clone(),
                                label: None,
                                preloaded_scheme: preloaded,
                            });
                            last_pkg = current;
                        }
                    }
                    next_poll_at = Instant::now() + FOREGROUND_POLL_INTERVAL;
                }
                thread::sleep(sleep_step);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_state(base: &std::path::Path) -> AppStateInner {
        let paths = AppPaths {
            config_dir: base.join("config"),
            data_dir: base.join("data"),
            cache_dir: base.join("cache"),
            runtime_dir: base.join("runtime"),
            documents_dir: base.join("documents"),
            pictures_dir: base.join("pictures"),
        };
        let id = InstanceId::default_instance();
        paths.ensure_dirs().expect("ensure dirs");
        paths.ensure_instance_dirs(&id).expect("ensure inst dirs");
        let mut inst = InstanceSettings {
            instance_id: id.clone(),
            overlay_opacity: 0.65,
            ..Default::default()
        };
        inst.audio.volume = 80;
        inst.audio.muted = false;
        let mut instances = BTreeMap::new();
        instances.insert(id.clone(), inst);
        let (ui_tx, ui_rx) = unbounded();
        let scheme_store = SchemeStore::from_paths(&paths);
        let macro_library = MacroLibrary::from_paths(&paths);
        AppStateInner {
            paths,
            global: GlobalSettings::default(),
            shortcuts: ShortcutConfig::default(),
            instances,
            instance_states: HashMap::new(),
            provisioning: HashMap::new(),
            player_states: HashMap::new(),
            apps_by_instance: HashMap::new(),
            notifications: Vec::new(),
            notification_mute: NotificationMute::NotMuted,
            notification_snoozed_until: None,
            active_instance_id: id,
            host_caps: HostCapabilities {
                kvm_accessible: false,
                cpu_virtualization: false,
                qemu_version: None,
                gpus: Vec::new(),
            },
            host_refresh_hz: None,
            selected_gpu: None,
            ports: PortAllocator::new(),
            installer: Arc::new(PackageInstaller::new()),
            scheme_store,
            macro_library,
            sync_registry: SyncRegistry::new(),
            eco_controller: EcoController::new(15),
            location_store: LocationStore::default(),
            audio_worker: None,
            clipboard_guard: ClipboardSyncGuard::new(CLIPBOARD_DEDUP_WINDOW),
            running: HashMap::new(),
            starting: HashSet::new(),
            stopping: HashSet::new(),
            pending_recording_joins: Vec::new(),
            active_scheme_file: empty_passthrough_scheme_file("default"),
            fallback_scheme: empty_passthrough_scheme_file("default")
                .active_scheme()
                .cloned()
                .expect("fallback scheme"),
            has_active_app_profile: false,
            active_app_tabs: Vec::new(),
            active_tab_pkg: None,
            install_progress: None,
            controls_enabled: true,
            overlay_visible: true,
            overlay_opacity: 0.65,
            volume: 80,
            muted: false,
            mute_all: false,
            always_on_top: false,
            sidebar_expanded: true,
            pointer_locked: false,
            boot_dismissed: false,
            uninstall_mode: false,
            controls_editor_open: false,
            guide_drawer_open: false,
            screen_locked: false,
            fullscreen: false,
            force_setup: false,
            start_manager: false,
            pending_launch_pkg: None,
            recently_closed_pkg: None,
            latest_screenshot_path: None,
            ui_tx,
            ui_rx,
            dirty_instance_persist: false,
            dirty_global_persist: false,
            locale_listeners: Vec::new(),
        }
    }

    #[test]
    fn switching_profiles_flushes_the_old_settings_and_restores_the_new_ones() {
        let dir = std::env::temp_dir().join(format!("qp-switch-test-{}", uuid::Uuid::new_v4()));
        let mut st = make_test_state(&dir);
        let first = st.active_instance_id.clone();
        let second = InstanceId::new("inst-2").unwrap();
        let mut next = InstanceSettings {
            instance_id: second.clone(),
            is_default: false,
            overlay_opacity: 0.25,
            overlay_visible: false,
            game_controls_enabled: false,
            ..Default::default()
        };
        next.audio.volume = 17;
        next.audio.muted = true;
        st.add_instance_to_map(next);
        st.apply_volume_live(55, false, false);
        st.set_overlay_opacity_live(0.42);
        st.pointer_locked = true;
        st.active_tab_pkg = Some("com.example.test".to_string());

        st.activate_instance(&second);
        assert_eq!(st.active_instance_id, second);
        assert!(st.starting.is_empty() && st.running.is_empty());
        assert!(!st.dirty_instance_persist);
        assert_eq!(load_instance_settings(&st.paths, &first).unwrap().audio.volume, 55);
        assert_eq!(st.volume, 17);
        assert!(st.muted && !st.overlay_visible && !st.controls_enabled);
        assert_eq!(st.overlay_opacity, 0.25);
        assert!(st.active_tab_pkg.is_none() && !st.pointer_locked);
        assert!(st.ui_rx.try_iter().any(|e| matches!(e, UiEvent::ActiveInstanceChanged)));

        st.activate_instance(&second);
        assert!(st.ui_rx.try_iter().all(|e| !matches!(e, UiEvent::ActiveInstanceChanged)));
        st.activate_instance(&InstanceId::new("unknown").unwrap());
        assert_eq!(st.active_instance_id, second);
        st.remove_instance_from_map(&second);
        assert_eq!(st.active_instance_id, first);
        assert_eq!(st.volume, 55);
        assert!((st.overlay_opacity - 0.42).abs() < 1e-6);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn versioned_launch_paths_do_not_mix_runtime_images() {
        let dir = std::env::temp_dir().join(format!("qp-launch-test-{}", uuid::Uuid::new_v4()));
        let st = make_test_state(&dir);
        let paths = &st.paths;
        let runtime = paths.runtime_cache_dir();
        std::fs::create_dir_all(&runtime).unwrap();
        std::fs::create_dir_all(paths.kernels_dir()).unwrap();
        let a13 = st.active_instance().clone();
        let a17 = a13
            .clone()
            .for_android_version(qp_core::models::AndroidVersion::Android17, true);
        let kernel = resolve_kernel_bzimage(paths);
        for image in [
            runtime.join("system.efs"),
            runtime.join("initrd-gki61.img"),
            runtime.join(TETO_OVERLAY_FILENAME),
            kernel.clone(),
            paths.a17_system(),
            paths.a17_kernel(),
            paths.a17_initrd(),
            paths.a17_bridge(),
            paths.a17_gapps(),
        ] {
            std::fs::write(image, b"test").unwrap();
        }
        let legacy = st.build_launch_spec(&a13, None);
        assert!(st.is_provisioned_for(33));
        assert_eq!(legacy.kernel_path, Some(kernel));
        assert_eq!(legacy.system_efs, Some(runtime.join("system.efs")));
        assert_eq!(legacy.initrd_path, Some(runtime.join("initrd-gki61.img")));
        assert_eq!(
            legacy.teto_overlay,
            Some(runtime.join(TETO_OVERLAY_FILENAME))
        );
        assert!(legacy.gapps_image.is_none());
        let next = st.build_launch_spec(&a17, None);
        assert!(!st.is_provisioned_for(37), "unstamped images are not ready");
        assert_eq!(next.kernel_path, Some(paths.a17_kernel()));
        assert_eq!(next.system_efs, Some(paths.a17_system()));
        assert_eq!(next.initrd_path, Some(paths.a17_initrd()));
        assert_eq!(next.teto_overlay, Some(paths.a17_bridge()));
        assert_eq!(next.gapps_image, Some(paths.a17_gapps()));
        assert!(next.iso_fallback.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn android_volume_command_formats_and_clamps_percent() {
        assert_eq!(android_volume_cmd(0), "QP_CMD:VOL:0");
        assert_eq!(android_volume_cmd(34), "QP_CMD:VOL:34");
        assert_eq!(android_volume_cmd(100), "QP_CMD:VOL:100");
        assert_eq!(android_volume_cmd(255), "QP_CMD:VOL:100");
    }

    #[test]
    fn quantize_opacity_snaps_to_percent_and_clamps() {
        assert!((quantize_opacity(0.903_225_8) - 0.90).abs() < 1e-6);
        assert!((quantize_opacity(0.446) - 0.45).abs() < 1e-6);
        assert_eq!(quantize_opacity(-0.5), 0.0);
        assert_eq!(quantize_opacity(1.5), 1.0);
        assert_eq!(quantize_opacity(f32::NAN), 0.0);
    }

    #[test]
    fn live_opacity_and_volume_deduplicate_and_defer_persistence() {
        let dir = std::env::temp_dir().join(format!("qp-state-test-{}", uuid::Uuid::new_v4()));
        let mut st = make_test_state(&dir);
        let inst_file = st.paths.instance_config_file(&st.active_instance_id);
        let global_file = st.paths.settings_file();

        assert!(st.set_overlay_opacity_live(0.444));
        assert!(st.dirty_instance_persist);
        assert!(!inst_file.exists(), "live opacity must not write disk synchronously");
        assert!((st.overlay_opacity - 0.44).abs() < 1e-6);
        assert!(matches!(
            st.ui_rx.try_recv(),
            Ok(UiEvent::OverlayOpacityChanged(v)) if (v - 0.44).abs() < 1e-6
        ));

        // Same quantized value must not re-emit or flag dirty again.
        assert!(!st.set_overlay_opacity_live(0.442));
        assert!(st.ui_rx.try_recv().is_err());

        assert!(st.apply_volume_live(55, false, true));
        assert!(st.dirty_global_persist);
        assert!(!global_file.exists(), "live volume must not write disk synchronously");
        assert!(matches!(
            st.ui_rx.try_recv(),
            Ok(UiEvent::VolumeChanged {
                volume: 55,
                muted: false,
                mute_all: true
            })
        ));
        assert!(!st.apply_volume_live(55, false, true));
        assert!(st.ui_rx.try_recv().is_err());

        st.flush_deferred_persist();
        assert!(!st.dirty_instance_persist);
        assert!(!st.dirty_global_persist);
        assert!(inst_file.is_file());
        assert!(global_file.is_file());

        let saved_inst = load_instance_settings(&st.paths, &st.active_instance_id).expect("load inst");
        assert!((saved_inst.overlay_opacity - 0.44).abs() < 1e-6);
        assert_eq!(saved_inst.audio.volume, 55);
        let saved_global = load_global_settings(&st.paths).expect("load global");
        assert!(saved_global.manager.mute_all);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
