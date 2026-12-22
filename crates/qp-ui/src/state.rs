//! Shared application state coordinating XDG config, QEMU runners, low-latency input,
//! package installation, media capture, macros, sync, eco mode, and UI event forwarding.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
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
use qp_qemu::lifecycle::{AdbBootProbe, InstanceRunner, LifecycleEvent};
use qp_qemu::provision::{
    create_sparse_userdata, ensure_initrd_current, ensure_teto_overlay, resolve_kernel_bzimage,
    resolve_qemu_binary, InitrdPatchConfig, DEFAULT_USERDATA_SIZE_GB, TETO_OVERLAY_FILENAME,
};
use qp_qemu::FrameMailbox;
use tracing::{debug, error, info, warn};

const FOREGROUND_POLL_INTERVAL: Duration = Duration::from_secs(2);
const CLIPBOARD_DEDUP_WINDOW: Duration = Duration::from_millis(500);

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
    RefreshInstances,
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
    pub audio: Option<AudioController>,
    pub clipboard_guard: ClipboardSyncGuard,
    pub running: HashMap<InstanceId, RunningInstance>,
    pub active_scheme_file: ControlSchemeFile,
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
    load_toml(&file).map_err(|e| e.to_string())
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
    let host_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(4);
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
                    Ok(inst) => {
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

        let active_instance_id = requested_instance
            .filter(|id| instances.contains_key(id))
            .or_else(|| {
                let def = InstanceId::default_instance();
                instances.contains_key(&def).then_some(def)
            })
            .or_else(|| instances.keys().next().cloned())
            .unwrap_or_else(InstanceId::default_instance);

        let active_inst_snapshot = instances
            .get(&active_instance_id)
            .cloned()
            .unwrap_or_default();

        let host_caps = probe_host_capabilities();
        let selected_gpu = select_gpu(&host_caps.gpus, global.prefer_dedicated_gpu).cloned();

        let scheme_store = SchemeStore::from_paths(&paths);
        // Never bind a saved "default" scheme onto Android Home/Launcher at startup;
        // controls remain hidden and passthrough until an app with a scheme enters foreground.
        let active_scheme_file = empty_passthrough_scheme_file("default");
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

        let audio = match AudioController::discover() {
            Ok(ctrl) => Some(ctrl),
            Err(e) => {
                warn!("audio controller unavailable: {e}");
                None
            }
        };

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
            audio,
            clipboard_guard: ClipboardSyncGuard::new(CLIPBOARD_DEDUP_WINDOW),
            running: HashMap::new(),
            active_scheme_file,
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

    pub fn active_scheme(&self) -> &ControlScheme {
        self.active_scheme_file
            .active_scheme()
            .unwrap_or_else(|| &self.active_scheme_file.schemes[0])
    }

    pub fn is_provisioned(&self) -> bool {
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
        let system_efs = runtime.join("system.efs");
        let kernel = resolve_kernel_bzimage(&self.paths);
        let initrd = runtime.join("initrd-gki61.img");
        let teto_overlay = runtime.join(TETO_OVERLAY_FILENAME);
        let iso = self
            .paths
            .images_dir()
            .join(qp_qemu::provision::BLISS16_ISO.filename);

        let enable_cpu_pm = inst.vcpu_count as usize <= qp_qemu::physical_core_count().saturating_sub(2)
            && !self.eco_controller.is_global_enabled();
        VmLaunchSpec {
            settings: inst.clone(),
            paths: self.paths.clone(),
            gpu: self.selected_gpu.clone(),
            userdata_path: self.paths.instance_userdata_file(&inst.instance_id),
            system_efs: system_efs.is_file().then_some(system_efs),
            iso_fallback: iso.is_file().then_some(iso),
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

    /// Starts an instance VM, wires `InputRuntime` directly to `QemuInputSender`,
    /// and spawns lifecycle & boot-complete background workers.
    pub fn start_instance(&mut self, id: &InstanceId) -> Result<(), String> {
        if self.running.contains_key(id) {
            return Ok(());
        }
        let inst = self
            .instances
            .get(id)
            .cloned()
            .ok_or_else(|| format!("instance '{id}' not found"))?;

        self.paths
            .ensure_instance_dirs(id)
            .map_err(|e| e.to_string())?;
        let _ = std::fs::create_dir_all(self.paths.cache_dir.join("shaders"));

        let userdata_path = self.paths.instance_userdata_file(id);
        if !userdata_path.is_file() {
            info!(path = %userdata_path.display(), "creating sparse ext4 userdata image");
            create_sparse_userdata(&userdata_path, DEFAULT_USERDATA_SIZE_GB)
                .map_err(|e| e.to_string())?;
        }

        let adb_port = if inst.adb.enabled {
            let port = self
                .ports
                .allocate_tcp(Some(id), inst.adb.host_port, DEFAULT_FORWARD_SCAN_RANGE)
                .map_err(|e| e.to_string())?;
            Some(port)
        } else {
            None
        };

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

        match ensure_initrd_current(&self.paths, &InitrdPatchConfig::default()) {
            Ok(true) => info!("rebuilt initrd-gki61.img to latest schema before launch"),
            Ok(false) => {}
            Err(err) => warn!(
                ?err,
                "failed to refresh initrd-gki61.img schema; continuing with existing image"
            ),
        }

        if let Err(err) = ensure_teto_overlay(&self.paths, &mut |_| {}) {
            warn!(
                ?err,
                "failed to prepare dual ARM translation overlay; falling back to stock NDK translation"
            );
        }

        let spec = self.build_launch_spec(&inst, adb_port);
        let frame_mailbox = FrameMailbox::new();
        let (event_tx, event_rx) = unbounded();

        let runner = match InstanceRunner::start(&spec, frame_mailbox.clone(), event_tx, adb_probe) {
            Ok(r) => r,
            Err(err) => {
                if let Some(port) = adb_port {
                    self.ports.release(qp_guest::PortProtocol::Tcp, port);
                }
                return Err(err.to_string());
            }
        };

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

        let mut input_rt_cfg = InputRuntimeConfig::new(
            id.clone(),
            self.active_scheme_file.clone(),
            viewport,
        );
        let vcpu_count_for_input = inst.vcpu_count.max(1) as usize;
        input_rt_cfg.scheme_store = Some(self.scheme_store.clone());
        input_rt_cfg.max_touch_slots = runner.max_slots().max(1) as usize;
        input_rt_cfg.subpixel_touch = resolve_qemu_binary(&self.paths).1;
        input_rt_cfg.sync_registry = Some(Arc::clone(&self.sync_registry));
        input_rt_cfg.on_thread_start = Some(Box::new(move || {
            qp_qemu::apply_host_thread_tuning(vcpu_count_for_input, false, true);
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
            let _ = handle.set_overlay_opacity(self.overlay_opacity);
            if !self.controls_enabled {
                let _ = handle.send(HostInputEvent::SetBypass(true));
            }
        }

        self.eco_controller
            .register_instance(id.clone(), inst.fps_cap, inst.audio.muted);

        let poll_stop = Arc::new(AtomicBool::new(false));
        let latest_rgba = Arc::new(Mutex::new(None));

        let ui_tx = self.ui_tx.clone();
        let inst_id_ev = id.clone();
        let paths_ev = self.paths.clone();
        let adb_ev = adb_client.clone();
        let poll_stop_ev = Arc::clone(&poll_stop);
        let pending_launch = if *id == self.active_instance_id {
            self.pending_launch_pkg.take()
        } else {
            None
        };
        let input_handle_poller = input_handle.clone();
        let cmd_tx_ev = runner.guest_cmd_sender();
        let scheme_store_ev = self.scheme_store.clone();

        let lifecycle_thread = thread::Builder::new()
            .name(format!("qp-ui-lifecycle-{id}"))
            .spawn(move || {
                let mut boot_tasks_started = false;
                let mut poller_handle: Option<JoinHandle<()>> = None;
                let serial_fg_active = Arc::new(AtomicBool::new(false));
                while let Ok(ev) = event_rx.recv() {
                    match ev {
                        LifecycleEvent::StateChanged(ps) => {
                            let _ = ui_tx.send(UiEvent::PlayerStateChanged {
                                id: inst_id_ev.clone(),
                                state: ps,
                            });
                            if matches!(ps, PlayerState::Running) {
                                let _ = ui_tx.send(UiEvent::InstanceStateChanged {
                                    id: inst_id_ev.clone(),
                                    state: InstanceState::Running,
                                });
                            } else if matches!(ps, PlayerState::Stopped | PlayerState::Error) {
                                let _ = ui_tx.send(UiEvent::InstanceStateChanged {
                                    id: inst_id_ev.clone(),
                                    state: InstanceState::Stopped,
                                });
                            }
                        }
                        LifecycleEvent::Milestone(milestone) => {
                            let _ = ui_tx.send(UiEvent::BootMilestone {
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
                                        ui_tx: ui_tx.clone(),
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
                                                // Give qp_fg_watch --serial-rx a moment to open /dev/ttyS0.
                                                thread::sleep(Duration::from_secs(2));
                                                if let Err(err) =
                                                    tx.send_command(&format!("QP_CMD:LAUNCH:{pkg}"))
                                                {
                                                    warn!(?err, package_id = %pkg, "failed to auto-launch app over serial");
                                                }
                                            });
                                    }
                                }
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
                            let _ = ui_tx.send(UiEvent::BootFailed {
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
                            let _ = ui_tx.send(UiEvent::ForegroundAppChanged {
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
                                    let _ = ui_tx.send(UiEvent::AppIconReady {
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

        self.instance_states.insert(id.clone(), InstanceState::Running);
        self.player_states.insert(id.clone(), PlayerState::Starting);
        self.boot_dismissed = false;

        self.running.insert(
            id.clone(),
            RunningInstance {
                id: id.clone(),
                runner,
                input_runtime,
                input_handle,
                adb: adb_client,
                adb_port,
                frame_mailbox,
                recording: None,
                latest_rgba,
                foreground_pkg: None,
                boot_completed: false,
                graphics_ready_notified: false,
                poll_stop,
                lifecycle_thread,
            },
        );

        self.emit(UiEvent::InstanceStateChanged {
            id: id.clone(),
            state: InstanceState::Running,
        });
        self.emit(UiEvent::PlayerStateChanged {
            id: id.clone(),
            state: PlayerState::Starting,
        });
        info!(instance = %id, "instance started");
        Ok(())
    }

    pub fn stop_instance(&mut self, id: &InstanceId) {
        let Some(mut run) = self.running.remove(id) else {
            return;
        };
        info!(instance = %id, "stopping instance");
        run.poll_stop.store(true, Ordering::SeqCst);
        if let Some(rec) = run.recording.take() {
            finish_recording_handle(rec, id.clone(), self.ui_tx.clone());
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
        self.pointer_locked = false;
        if *id == self.active_instance_id {
            self.active_app_tabs.clear();
            self.active_tab_pkg = None;
        }
        self.emit(UiEvent::InstanceStateChanged {
            id: id.clone(),
            state: InstanceState::Stopped,
        });
        self.emit(UiEvent::PlayerStateChanged {
            id: id.clone(),
            state: PlayerState::Stopped,
        });
        self.emit(UiEvent::PointerLockChanged(false));
    }

    pub fn take_all_running(&mut self) -> Vec<RunningInstance> {
        let ids: Vec<InstanceId> = self.running.keys().cloned().collect();
        let mut taken = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(mut run) = self.running.remove(&id) {
                info!(instance = %id, "taking running instance for shutdown");
                run.poll_stop.store(true, Ordering::SeqCst);
                if let Some(rec) = run.recording.take() {
                    finish_recording_handle(rec, id.clone(), self.ui_tx.clone());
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
        let taken = self.take_all_running();
        Self::stop_running_instances_blocking(taken);
    }

    pub fn install_package_async(&self, path: PathBuf) {
        let Some(adb) = self.active_adb() else {
            self.toast(self.tr("install.err_guest_not_ready"), true);
            return;
        };
        if self.installer.is_busy() {
            self.toast(self.tr("install.err_busy"), true);
            return;
        }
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

                let abis = ["x86_64", "arm64-v8a", "x86", "armeabi-v7a"];
                let res = installer.install_package(&adb, &path, &abis, None, Some(&ptx));
                drop(ptx);
                let _ = prog_thread.join();

                match res {
                    Ok(ok) => {
                        let app_name = ok
                            .display_name
                            .or(ok.package_name)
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
                        if let Ok(apps) = list_installed_apps(&adb, &paths, false) {
                            let _ = ui_tx.send(UiEvent::AppsRefreshed { id, apps });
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

        let Some(run) = self.running.get_mut(&id) else {
            self.toast(tr(locale, "install.err_guest_not_ready"), true);
            return;
        };
        if let Some(handle) = run.recording.take() {
            finish_recording_handle(handle, id, ui_tx);
            return;
        }

        let cfg = RecordingConfig {
            width: inst.display.width.max(320),
            height: inst.display.height.max(240),
            fps: inst.fps_cap.clamp(15, 60),
            output_dir,
            app_name,
            container: RecordingContainer::Mp4,
            bitrate_kbps: 8_000,
            capture_audio: false,
            audio_source: None,
        };

        let mut recorder = match ScreenRecorder::start(cfg) {
            Ok(rec) => rec,
            Err(err) => {
                warn!(?err, "failed to start screen recording");
                self.toast(tr(locale, err.i18n_key()), true);
                return;
            }
        };

        let output_path = recorder.output_path().to_path_buf();
        let (frame_tx, frame_rx) = unbounded::<(u32, u32, Vec<u8>)>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop_flag);

        let thread = thread::Builder::new()
            .name(format!("qp-rec-{id}"))
            .spawn(move || {
                while !stop_worker.load(Ordering::Relaxed) {
                    match frame_rx.recv_timeout(Duration::from_millis(100)) {
                        Ok((_w, _h, rgba)) => {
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

    pub fn apply_volume(&mut self, vol: u8, muted: bool, mute_all: bool) {
        let clamped = vol.min(100);
        self.volume = clamped;
        self.muted = muted;
        self.mute_all = mute_all;

        let id = self.active_instance_id.clone();
        let qemu_pid = self.running.get(&id).map(|r| r.runner.pid());
        let hint = format!("QemuPlay-{id}");

        if let Some(inst) = self.instances.get_mut(&id) {
            inst.audio.volume = clamped;
            inst.audio.muted = muted;
            let inst_clone = inst.clone();
            self.persist_instance(&inst_clone);
        }
        self.global.manager.mute_all = mute_all;
        self.persist_global();

        self.eco_controller.set_explicit_mute(&id, muted);

        if let Some(ref mut audio) = self.audio {
            if let Err(err) = audio.set_volume(&id, clamped, qemu_pid, Some(&hint)) {
                debug!(?err, "failed to apply stream volume");
            }
            if let Err(err) = audio.set_instance_muted(&id, muted, qemu_pid, Some(&hint)) {
                debug!(?err, "failed to apply stream mute");
            }
            let all_insts: Vec<(InstanceId, Option<u32>, Option<&str>)> = self
                .running
                .iter()
                .map(|(rid, r)| (rid.clone(), Some(r.runner.pid()), None))
                .collect();
            if let Err(err) = audio.set_mute_all(mute_all, &all_insts) {
                debug!(?err, "failed to apply mute_all");
            }
        }

        self.emit(UiEvent::VolumeChanged {
            volume: clamped,
            muted,
            mute_all,
        });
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

    #[allow(dead_code)]
    pub fn nav_recent(&self) {
        if let Some(h) = self.active_input_handle() {
            if h.send(HostInputEvent::NavRecent).is_ok() {
                return;
            }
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
        if let Some(handle) = self.active_input_handle() {
            if handle.send(HostInputEvent::Text(text.clone())).is_ok() {
                return;
            }
        }
        if let Some(adb) = self.active_adb() {
            thread::spawn(move || {
                if let Err(err) = type_unicode_text(&adb, &text) {
                    warn!(?err, "unicode text send failed");
                }
            });
        }
    }

    pub fn launch_app_async(&mut self, package_id: String, activity: Option<String>) {
        if self
            .recently_closed_pkg
            .as_ref()
            .is_some_and(|(pkg, _)| pkg == &package_id)
        {
            self.recently_closed_pkg = None;
        }
        let id = self.active_instance_id.clone();
        if !self.running.contains_key(&id) {
            self.pending_launch_pkg = Some(package_id);
            if let Err(err) = self.start_instance(&id) {
                self.toast(err, true);
            }
            return;
        }
        if let Some(adb) = self.active_adb() {
            let ui_tx = self.ui_tx.clone();
            let locale = self.locale();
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
        } else if let Some(cmd_tx) = self
            .running
            .get(&id)
            .map(|r| r.runner.guest_cmd_sender())
        {
            let pkg = package_id.clone();
            thread::spawn(move || {
                if let Err(err) = cmd_tx.send_command(&format!("QP_CMD:LAUNCH:{pkg}")) {
                    warn!(?err, package_id = %pkg, "failed to launch guest app over serial");
                }
            });
        }
        self.load_scheme_for_package(&package_id);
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

    pub fn set_overlay_opacity(&mut self, opacity: f32) {
        let clamped = opacity.clamp(0.0, 1.0);
        self.overlay_opacity = clamped;
        let inst = self.active_instance_mut();
        inst.overlay_opacity = clamped;
        let clone = inst.clone();
        self.persist_instance(&clone);
        if let Some(handle) = self.active_input_handle() {
            let _ = handle.set_overlay_opacity(clamped);
        }
        self.emit(UiEvent::OverlayOpacityChanged(clamped));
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
                self.active_instance_id = first;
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

fn finish_recording_handle(mut rec: RecordingHandle, id: InstanceId, ui_tx: Sender<UiEvent>) {
    rec.stop_flag.store(true, Ordering::SeqCst);
    let path = rec.output_path.clone();
    drop(rec.frame_tx);
    if let Some(h) = rec.thread.take() {
        thread::spawn(move || {
            let _ = h.join();
        });
    }
    let _ = ui_tx.send(UiEvent::RecordingChanged {
        id,
        active: false,
        path: Some(path),
    });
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
                    if let Ok(current) = adb.foreground_package() {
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
