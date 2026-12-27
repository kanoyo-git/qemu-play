//! Dedicated ultra-low-latency input runtime thread using `crossbeam-channel`
//! and monotonic next-deadline waits (`recv` / `recv_timeout`, zero sleep polling).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded, RecvTimeoutError, Sender};
use parking_lot::{Mutex, RwLock};
use qp_core::keymap::ControlSchemeFile;
use qp_core::macro_model::{MacroEvent, MacroScript, PointerButton};
use qp_core::models::InstanceId;

use crate::engine::{
    pan_interval_for_target_fps, InputGateState, KeymapperEngine, OverlayActiveState,
    OverlaySnapshot, SchemeStore, PAN_STEP_INTERVAL_MS,
};
use crate::gamepad::{GamepadConfig, GamepadPollEvent, GamepadPoller, NativeGamepadEvent};
use crate::macro_engine::{MacroPlaybackStatus, MacroPlayer, MacroRecorder, RecorderState};
use crate::qkey::qnum_to_canonical;
use crate::sink::{GuestInputEvent, HostInputEvent, HostMouseButton, InputSink, TouchKind, ViewportGeometry};
use crate::sync::{MirroredInputEvent, SyncController, SyncRegistry, SyncTarget, SyncVisualState};
use crate::touch_pool::{SlotOwner, QEMU_MULTITOUCH_MAX_SLOTS};
use crate::InputError;

const GAMEPAD_POLL_CONNECTED: Duration = Duration::from_millis(4);
const GAMEPAD_POLL_IDLE: Duration = Duration::from_millis(250);
const MAX_NATIVE_GAMEPAD_EVENTS: usize = 256;

fn is_pan_barrier(cmd: &RuntimeCommand) -> bool {
    matches!(
        cmd,
        RuntimeCommand::Flush(_)
            | RuntimeCommand::Shutdown
            | RuntimeCommand::SetScheme { .. }
            | RuntimeCommand::SetSchemeAsync(_)
            | RuntimeCommand::SetAppPackage { .. }
            | RuntimeCommand::Host(
                HostInputEvent::FocusChanged(_)
                    | HostInputEvent::ImeActive(_)
                    | HostInputEvent::SetBypass(_)
                    | HostInputEvent::ToggleAimLock
                    | HostInputEvent::SwitchScheme(_)
                    | HostInputEvent::LoadAppScheme { .. }
                    | HostInputEvent::MouseButton { down: true, .. }
            )
    )
}

/// Configuration passed when spawning a dedicated `InputRuntime` worker thread.
pub struct InputRuntimeConfig {
    pub instance_id: InstanceId,
    pub scheme_file: ControlSchemeFile,
    pub scheme_store: Option<SchemeStore>,
    pub viewport: ViewportGeometry,
    pub max_touch_slots: usize,
    pub subpixel_touch: bool,
    pub gamepad: GamepadConfig,
    pub sync_registry: Option<Arc<Mutex<SyncRegistry>>>,
    /// Optional hook run at the start of the spawned input worker thread (affinity/nice/timerslack).
    pub on_thread_start: Option<Box<dyn FnOnce() + Send>>,
}

impl InputRuntimeConfig {
    pub fn new(
        instance_id: InstanceId,
        scheme_file: ControlSchemeFile,
        viewport: ViewportGeometry,
    ) -> Self {
        let gamepad = GamepadConfig::from_settings(&scheme_file.gamepad_settings);
        Self {
            instance_id,
            scheme_file,
            scheme_store: None,
            viewport,
            max_touch_slots: QEMU_MULTITOUCH_MAX_SLOTS,
            subpixel_touch: false,
            gamepad,
            sync_registry: None,
            on_thread_start: None,
        }
    }
}

enum RuntimeCommand {
    Host(HostInputEvent),
    SetScheme {
        file: ControlSchemeFile,
        reply: Sender<Result<(), InputError>>,
    },
    SetSchemeAsync(ControlSchemeFile),
    SetAppPackage {
        package: String,
        reply: Sender<Result<(), InputError>>,
    },
    SetOverlayOpacity(f32),
    SetTargetFps(u32),
    SetGamepadConfig(GamepadConfig),
    StartMacroRecording,
    PauseMacroRecording,
    ResumeMacroRecording,
    StopMacroRecording(Sender<Option<Vec<MacroEvent>>>),
    StartMacroPlayback {
        script: MacroScript,
        library: HashMap<String, MacroScript>,
        reply: Sender<Result<(), InputError>>,
    },
    PauseMacroPlayback,
    ResumeMacroPlayback,
    StopMacroPlayback,
    SyncStart {
        followers: Vec<Arc<dyn SyncTarget>>,
        reply: Sender<Result<(), InputError>>,
    },
    SyncAttach {
        target: Arc<dyn SyncTarget>,
        reply: Sender<Result<(), InputError>>,
    },
    SyncDetach(InstanceId),
    SyncSetPaused(bool),
    SyncStop,
    SyncSetMacroEnabled(bool),
    InjectMirrored(MirroredInputEvent),
    Flush(Sender<()>),
    Shutdown,
}

struct SharedState {
    instance_id: InstanceId,
    pointer_locked: AtomicBool,
    gate_state: AtomicU8,
    recording_state: AtomicU8,
    macro_active: AtomicBool,
    sync_leader: AtomicBool,
    overlay_version: AtomicU64,
    pan_interval_us: AtomicU64,
    viewport: RwLock<ViewportGeometry>,
    overlay: RwLock<OverlaySnapshot>,
    overlay_active: RwLock<OverlayActiveState>,
    macro_status: RwLock<MacroPlaybackStatus>,
    sync_state: RwLock<SyncVisualState>,
    connected_gamepads: RwLock<Vec<(u8, String)>>,
    native_gamepad_events: Mutex<VecDeque<NativeGamepadEvent>>,
}

impl SharedState {
    fn publish_overlay_full(&self, snap: OverlaySnapshot, active: OverlayActiveState) {
        *self.overlay.write() = snap;
        *self.overlay_active.write() = active;
        self.overlay_version.fetch_add(1, Ordering::Release);
    }

    fn publish_overlay_active(&self, active: OverlayActiveState) {
        *self.overlay_active.write() = active;
        self.overlay_version.fetch_add(1, Ordering::Release);
    }

    fn publish_macro(&self, status: MacroPlaybackStatus) {
        let active = status.state != crate::macro_engine::PlaybackState::Idle;
        self.macro_active.store(active, Ordering::Release);
        *self.macro_status.write() = status;
    }

    fn publish_sync(&self, state: SyncVisualState) {
        let is_leader = matches!(state.role, crate::sync::SyncRole::Leader);
        self.sync_leader.store(is_leader, Ordering::Release);
        *self.sync_state.write() = state;
    }
}

/// Lock-free producer handle cloned freely by GTK4 UI widgets and sync leaders.
#[derive(Clone)]
pub struct InputHandle {
    tx: Sender<RuntimeCommand>,
    shared: Arc<SharedState>,
}

impl InputHandle {
    /// Enqueues a host input event without blocking or allocating a mutex guard.
    pub fn send(&self, event: HostInputEvent) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::Host(event))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn instance_id(&self) -> &InstanceId {
        &self.shared.instance_id
    }

    pub fn is_pointer_locked(&self) -> bool {
        self.shared.pointer_locked.load(Ordering::Acquire)
    }

    pub fn gate_state(&self) -> InputGateState {
        InputGateState::from_u8(self.shared.gate_state.load(Ordering::Acquire))
    }

    pub fn is_macro_recording(&self) -> bool {
        self.shared.recording_state.load(Ordering::Acquire) == 1
    }

    pub fn is_macro_active(&self) -> bool {
        self.shared.macro_active.load(Ordering::Acquire)
    }

    pub fn is_sync_leader(&self) -> bool {
        self.shared.sync_leader.load(Ordering::Acquire)
    }

    pub fn overlay_version(&self) -> u64 {
        self.shared.overlay_version.load(Ordering::Acquire)
    }

    /// Returns the active pan cadence interval (2 ms <= 240 Hz, 1 ms > 240 Hz) lock-free.
    pub fn pan_interval(&self) -> Duration {
        Duration::from_micros(self.shared.pan_interval_us.load(Ordering::Acquire).max(500))
    }

    /// Updates guest target FPS for pan cadence tuning (1 ms > 240 Hz, 2 ms <= 240 Hz).
    pub fn set_target_fps(&self, target_fps: u32) -> Result<(), InputError> {
        let interval = pan_interval_for_target_fps(target_fps);
        self.shared
            .pan_interval_us
            .store(interval.as_micros() as u64, Ordering::Release);
        self.tx
            .send(RuntimeCommand::SetTargetFps(target_fps))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn viewport(&self) -> ViewportGeometry {
        *self.shared.viewport.read()
    }

    /// Returns compact active-control HUD state without cloning any control strings.
    pub fn overlay_active_state(&self) -> OverlayActiveState {
        self.shared.overlay_active.read().clone()
    }

    pub fn overlay_snapshot(&self) -> OverlaySnapshot {
        let mut snap = self.shared.overlay.read().clone();
        let active = self.shared.overlay_active.read();
        snap.has_active_profile = active.has_active_profile;
        snap.aim_locked = active.aim_locked;
        snap.aim_suspended = active.aim_suspended;
        for (idx, ctrl) in snap.controls.iter_mut().enumerate() {
            ctrl.active = active.is_active(idx);
        }
        snap
    }

    pub fn macro_status(&self) -> MacroPlaybackStatus {
        self.shared.macro_status.read().clone()
    }

    pub fn sync_state(&self) -> SyncVisualState {
        self.shared.sync_state.read().clone()
    }

    pub fn connected_gamepads(&self) -> Vec<(u8, String)> {
        self.shared.connected_gamepads.read().clone()
    }

    /// Drains any pending raw controller events emitted while `GamepadMode::Native` is active.
    pub fn drain_native_gamepad_events(&self) -> Vec<NativeGamepadEvent> {
        self.shared.native_gamepad_events.lock().drain(..).collect()
    }

    pub fn set_scheme(&self, file: ControlSchemeFile) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::SetScheme { file, reply })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
    }

    /// Replaces the active control scheme without waiting for a worker reply.
    pub fn set_scheme_async(&self, file: ControlSchemeFile) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SetSchemeAsync(file))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn set_app_package(&self, package: impl Into<String>) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::SetAppPackage {
                package: package.into(),
                reply,
            })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
    }

    pub fn set_overlay_opacity(&self, opacity: f32) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SetOverlayOpacity(opacity))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn set_gamepad_config(&self, config: GamepadConfig) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SetGamepadConfig(config))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn start_macro_recording(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::StartMacroRecording)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn pause_macro_recording(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::PauseMacroRecording)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn resume_macro_recording(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::ResumeMacroRecording)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn stop_macro_recording(&self) -> Result<Option<Vec<MacroEvent>>, InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::StopMacroRecording(reply))
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)
    }

    pub fn start_macro_playback(
        &self,
        script: MacroScript,
        library: HashMap<String, MacroScript>,
    ) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::StartMacroPlayback {
                script,
                library,
                reply,
            })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
    }

    pub fn pause_macro_playback(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::PauseMacroPlayback)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn resume_macro_playback(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::ResumeMacroPlayback)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn stop_macro_playback(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::StopMacroPlayback)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn sync_start(&self, followers: Vec<Arc<dyn SyncTarget>>) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::SyncStart { followers, reply })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
    }

    pub fn sync_attach(&self, target: Arc<dyn SyncTarget>) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::SyncAttach { target, reply })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
    }

    pub fn sync_detach(&self, follower_id: InstanceId) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SyncDetach(follower_id))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn sync_set_paused(&self, paused: bool) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SyncSetPaused(paused))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn sync_stop(&self) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SyncStop)
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn sync_set_macro_enabled(&self, enabled: bool) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::SyncSetMacroEnabled(enabled))
            .map_err(|_| InputError::ChannelClosed)
    }

    pub fn inject_mirrored(&self, packet: MirroredInputEvent) -> Result<(), InputError> {
        self.tx
            .send(RuntimeCommand::InjectMirrored(packet))
            .map_err(|_| InputError::ChannelClosed)
    }

    /// Waits until all previously queued commands have been processed on the input thread.
    pub fn flush(&self) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::Flush(reply))
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)
    }
}

impl SyncTarget for InputHandle {
    fn instance_id(&self) -> &InstanceId {
        &self.shared.instance_id
    }

    fn viewport(&self) -> ViewportGeometry {
        self.viewport()
    }

    fn send_mirrored(&self, event: MirroredInputEvent) -> Result<(), InputError> {
        self.inject_mirrored(event)
    }
}

/// Owns the dedicated input thread and shuts it down cleanly on drop.
pub struct InputRuntime {
    handle: InputHandle,
    thread: Option<JoinHandle<()>>,
}

impl InputRuntime {
    pub fn spawn<S: InputSink>(config: InputRuntimeConfig, sink: S) -> Result<Self, InputError> {
        let (tx, rx) = unbounded::<RuntimeCommand>();

        let mut engine = KeymapperEngine::new(
            config.scheme_file,
            config.viewport,
            config.max_touch_slots,
        )
        .with_subpixel_touch(config.subpixel_touch);
        if let Some(store) = config.scheme_store {
            engine = engine.with_store(store);
        }

        let initial_overlay = engine.overlay_snapshot();
        let initial_overlay_active = engine.overlay_active_state();
        let initial_gate = engine.gate_state();
        let initial_vp = config.viewport;
        let sync = SyncController::new(config.instance_id.clone(), config.sync_registry);
        let initial_sync = sync.visual_state();

        let shared = Arc::new(SharedState {
            instance_id: config.instance_id.clone(),
            pointer_locked: AtomicBool::new(false),
            gate_state: AtomicU8::new(initial_gate as u8),
            recording_state: AtomicU8::new(0),
            macro_active: AtomicBool::new(false),
            sync_leader: AtomicBool::new(false),
            overlay_version: AtomicU64::new(1),
            pan_interval_us: AtomicU64::new(PAN_STEP_INTERVAL_MS * 1_000),
            viewport: RwLock::new(initial_vp),
            overlay: RwLock::new(initial_overlay),
            overlay_active: RwLock::new(initial_overlay_active),
            macro_status: RwLock::new(MacroPlaybackStatus::default()),
            sync_state: RwLock::new(initial_sync),
            connected_gamepads: RwLock::new(Vec::new()),
            native_gamepad_events: Mutex::new(VecDeque::with_capacity(MAX_NATIVE_GAMEPAD_EVENTS)),
        });

        let thread_shared = Arc::clone(&shared);
        let on_thread_start = config.on_thread_start;
        let thread = thread::Builder::new()
            .name(format!("qp-input-{}", config.instance_id.as_str()))
            .spawn(move || {
                if let Some(hook) = on_thread_start {
                    hook();
                }
                run_worker_loop(engine, config.gamepad, sync, sink, rx, thread_shared);
            })
            .map_err(InputError::ThreadSpawn)?;

        Ok(Self {
            handle: InputHandle { tx, shared },
            thread: Some(thread),
        })
    }

    pub fn handle(&self) -> InputHandle {
        self.handle.clone()
    }

    pub fn shutdown(mut self) {
        self.shutdown_inner();
    }

    fn shutdown_inner(&mut self) {
        if let Some(join) = self.thread.take() {
            let _ = self.handle.tx.send(RuntimeCommand::Shutdown);
            if let Err(err) = join.join() {
                tracing::warn!(?err, "input worker thread panicked during shutdown");
            }
        }
    }
}

impl Drop for InputRuntime {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

/// Wraps the real `InputSink` so outgoing local guest events mirror to sync followers
/// while injected mirrored events bypass re-broadcasting.
struct MirroringSink<S: InputSink> {
    inner: S,
    sync: SyncController,
    viewport: ViewportGeometry,
    suppress_mirror: bool,
}

impl<S: InputSink> InputSink for MirroringSink<S> {
    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
        if !self.suppress_mirror {
            self.sync.mirror_guest_event(&event, &self.viewport);
        }
        self.inner.send(event)
    }

    fn begin_batch(&mut self) {
        self.inner.begin_batch();
    }

    fn end_batch(&mut self) -> Result<(), InputError> {
        self.inner.end_batch()
    }

    fn flush(&mut self) -> Result<(), InputError> {
        self.inner.flush()
    }
}

fn run_worker_loop<S: InputSink>(
    mut engine: KeymapperEngine,
    gamepad_cfg: GamepadConfig,
    sync: SyncController,
    sink: S,
    rx: crossbeam_channel::Receiver<RuntimeCommand>,
    shared: Arc<SharedState>,
) {
    let mut msink = MirroringSink {
        inner: sink,
        sync,
        viewport: engine.viewport(),
        suppress_mirror: false,
    };
    let mut recorder = MacroRecorder::new();
    let mut macro_player = MacroPlayer::new();
    let mut gamepad = GamepadPoller::new(gamepad_cfg);
    let mut gp_buf = Vec::with_capacity(16);
    let mut next_gp_poll_at: Option<Instant> = gamepad.is_available().then(Instant::now);
    *shared.connected_gamepads.write() = gamepad.connected_controllers();
    let mut pan_stat_window_start = Instant::now();
    let mut pan_stat_rel_in: u64 = 0;
    let mut pan_stat_emits: u64 = 0;
    let mut pan_stat_prev_emit: Option<Instant> = None;
    let mut pan_stat_dt_min_us: u64 = u64::MAX;
    let mut pan_stat_dt_max_us: u64 = 0;
    let mut last_published_locked = shared.pointer_locked.load(Ordering::Relaxed);
    let mut last_published_gate = shared.gate_state.load(Ordering::Relaxed);
    let mut batch: Vec<RuntimeCommand> = Vec::with_capacity(32);
    let mut running = true;

    while running {
        let now = Instant::now();
        let next_engine_dl = engine.next_deadline();
        let next_macro_dl = macro_player.next_deadline();
        let next_gp_dl = if gamepad.is_available() {
            let interval = if gamepad.has_connected_controllers() {
                GAMEPAD_POLL_CONNECTED
            } else {
                GAMEPAD_POLL_IDLE
            };
            Some(*next_gp_poll_at.get_or_insert(now + interval))
        } else {
            next_gp_poll_at = None;
            None
        };

        let earliest = [next_engine_dl, next_macro_dl, next_gp_dl]
            .into_iter()
            .flatten()
            .min();

        let first_cmd = match earliest {
            None => rx.recv().ok(),
            Some(dl) => {
                let timeout = dl.saturating_duration_since(now);
                match rx.recv_timeout(timeout) {
                    Ok(cmd) => Some(cmd),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
        };

        batch.clear();
        if let Some(cmd) = first_cmd {
            batch.push(cmd);
            while let Ok(next_cmd) = rx.try_recv() {
                batch.push(next_cmd);
            }
        }

        let batch_now = Instant::now();
        msink.begin_batch();
        let mut batch_pan: Option<(f64, f64, bool)> = None;
        let mut batch_abs: Option<(f64, f64)> = None;
        let debug_pan = tracing::enabled!(tracing::Level::DEBUG);
        for cmd in batch.drain(..) {
            if let RuntimeCommand::Host(HostInputEvent::MouseMoveRel { dx, dy }) = cmd {
                let (bx, by, paced) = batch_pan.unwrap_or((0.0, 0.0, false));
                batch_pan = Some((bx + dx, by + dy, paced));
                if debug_pan {
                    pan_stat_rel_in = pan_stat_rel_in.saturating_add(1);
                }
                continue;
            }
            if let RuntimeCommand::Host(HostInputEvent::MouseMoveRelPaced { dx, dy }) = cmd {
                let (bx, by, _) = batch_pan.unwrap_or((0.0, 0.0, true));
                batch_pan = Some((bx + dx, by + dy, true));
                if debug_pan {
                    pan_stat_rel_in = pan_stat_rel_in.saturating_add(1);
                }
                continue;
            }
            if let RuntimeCommand::Host(HostInputEvent::MouseMoveAbs { x, y }) = cmd {
                batch_abs = Some((x, y));
                continue;
            }
            if let Some((ax, ay)) = batch_abs.take() {
                let _ = handle_command(
                    RuntimeCommand::Host(HostInputEvent::MouseMoveAbs { x: ax, y: ay }),
                    batch_now,
                    &mut engine,
                    &mut recorder,
                    &mut macro_player,
                    &mut gamepad,
                    &mut msink,
                    &shared,
                    &mut last_published_locked,
                    &mut last_published_gate,
                );
            }
            if is_pan_barrier(&cmd) {
                if let Some((bx, by, paced)) = batch_pan.take() {
                    if bx != 0.0 || by != 0.0 {
                        let pan_now = Instant::now();
                        if debug_pan {
                            pan_stat_emits = pan_stat_emits.saturating_add(1);
                            if let Some(prev) = pan_stat_prev_emit {
                                let dt_us = pan_now.saturating_duration_since(prev).as_micros() as u64;
                                pan_stat_dt_min_us = pan_stat_dt_min_us.min(dt_us);
                                pan_stat_dt_max_us = pan_stat_dt_max_us.max(dt_us);
                            }
                            pan_stat_prev_emit = Some(pan_now);
                        }
                        let pan_ev = if paced {
                            HostInputEvent::MouseMoveRelPaced { dx: bx, dy: by }
                        } else {
                            HostInputEvent::MouseMoveRel { dx: bx, dy: by }
                        };
                        let _ = handle_command(
                            RuntimeCommand::Host(pan_ev),
                            pan_now,
                            &mut engine,
                            &mut recorder,
                            &mut macro_player,
                            &mut gamepad,
                            &mut msink,
                            &shared,
                            &mut last_published_locked,
                            &mut last_published_gate,
                        );
                    }
                }
            }
            running = handle_command(
                cmd,
                batch_now,
                &mut engine,
                &mut recorder,
                &mut macro_player,
                &mut gamepad,
                &mut msink,
                &shared,
                &mut last_published_locked,
                &mut last_published_gate,
            );
            if !engine.is_pointer_locked() {
                batch_pan = None;
            }
            if !running {
                break;
            }
        }

        if !running {
            let _ = msink.end_batch();
            break;
        }

        if let Some((ax, ay)) = batch_abs.take() {
            let _ = handle_command(
                RuntimeCommand::Host(HostInputEvent::MouseMoveAbs { x: ax, y: ay }),
                Instant::now(),
                &mut engine,
                &mut recorder,
                &mut macro_player,
                &mut gamepad,
                &mut msink,
                &shared,
                &mut last_published_locked,
                &mut last_published_gate,
            );
        }

        if let Some((bx, by, paced)) = batch_pan.take() {
            if bx != 0.0 || by != 0.0 {
                let pan_now = Instant::now();
                if debug_pan {
                    pan_stat_emits = pan_stat_emits.saturating_add(1);
                    if let Some(prev) = pan_stat_prev_emit {
                        let dt_us = pan_now.saturating_duration_since(prev).as_micros() as u64;
                        pan_stat_dt_min_us = pan_stat_dt_min_us.min(dt_us);
                        pan_stat_dt_max_us = pan_stat_dt_max_us.max(dt_us);
                    }
                    pan_stat_prev_emit = Some(pan_now);
                }
                let pan_ev = if paced {
                    HostInputEvent::MouseMoveRelPaced { dx: bx, dy: by }
                } else {
                    HostInputEvent::MouseMoveRel { dx: bx, dy: by }
                };
                let _ = handle_command(
                    RuntimeCommand::Host(pan_ev),
                    pan_now,
                    &mut engine,
                    &mut recorder,
                    &mut macro_player,
                    &mut gamepad,
                    &mut msink,
                    &shared,
                    &mut last_published_locked,
                    &mut last_published_gate,
                );
            }
        }

        let tick_now = Instant::now();
        if debug_pan && tick_now.saturating_duration_since(pan_stat_window_start) >= Duration::from_secs(1) {
            if engine.is_pointer_locked() && pan_stat_rel_in > 0 {
                let dt_min = if pan_stat_dt_min_us == u64::MAX {
                    0
                } else {
                    pan_stat_dt_min_us
                };
                tracing::debug!(
                    rel_in = pan_stat_rel_in,
                    pan_emits = pan_stat_emits,
                    dt_min_us = dt_min,
                    dt_max_us = pan_stat_dt_max_us,
                    "aim pan cadence telemetry"
                );
            }
            pan_stat_window_start = tick_now;
            pan_stat_rel_in = 0;
            pan_stat_emits = 0;
            pan_stat_prev_emit = None;
            pan_stat_dt_min_us = u64::MAX;
            pan_stat_dt_max_us = 0;
        }
        if gamepad.is_available() && next_gp_poll_at.is_none_or(|dl| tick_now >= dl) {
            let interval = if gamepad.has_connected_controllers() {
                GAMEPAD_POLL_CONNECTED
            } else {
                GAMEPAD_POLL_IDLE
            };
            next_gp_poll_at = Some(tick_now + interval);
            gp_buf.clear();
            gamepad.poll(&mut gp_buf);
            if !gp_buf.is_empty() {
                let mut gp_topology_changed = false;
                for ev in gp_buf.drain(..) {
                    match ev {
                        GamepadPollEvent::Connected { .. }
                        | GamepadPollEvent::Disconnected { .. } => {
                            gp_topology_changed = true;
                        }
                        GamepadPollEvent::MappedKey { event } => {
                            if let Err(err) = engine.handle_event(event, tick_now, &mut msink) {
                                tracing::warn!(?err, "failed to dispatch gamepad key event");
                            }
                        }
                        GamepadPollEvent::AxisVector { stick, x, y, .. } => {
                            if let Err(err) =
                                engine.set_gamepad_stick(stick, x, y, tick_now, &mut msink)
                            {
                                tracing::warn!(?err, "failed to dispatch gamepad stick vector");
                            }
                        }
                        GamepadPollEvent::Native(native_ev) => {
                            let mut queue = shared.native_gamepad_events.lock();
                            if queue.len() >= MAX_NATIVE_GAMEPAD_EVENTS {
                                queue.pop_front();
                            }
                            queue.push_back(native_ev);
                        }
                    }
                }
                if gp_topology_changed {
                    *shared.connected_gamepads.write() = gamepad.connected_controllers();
                }
            }
        }

        if let Err(err) = engine.tick(tick_now, &mut msink) {
            tracing::warn!(?err, "keymapper tick failed");
        }
        let vp = engine.viewport();
        match macro_player.tick(tick_now, &vp, engine.touch_pool_mut(), &mut msink) {
            Ok(changed) => {
                if changed {
                    shared.publish_macro(macro_player.status(tick_now));
                }
            }
            Err(err) => {
                tracing::warn!(?err, "macro playback tick failed");
            }
        }
        if let Err(err) = msink.end_batch() {
            tracing::warn!(?err, "failed to flush batched input events");
        }

        publish_dirty_shared(
            &mut engine,
            &shared,
            &mut last_published_locked,
            &mut last_published_gate,
        );
    }

    // Guaranteed cleanup on shutdown so no virtual fingers or keys stay held in the guest.
    if let Err(err) = macro_player.stop(engine.touch_pool_mut(), &mut msink) {
        tracing::warn!(?err, "failed to release macro contacts during shutdown");
    }
    if let Err(err) = engine.handle_event(HostInputEvent::FocusChanged(false), Instant::now(), &mut msink)
    {
        tracing::warn!(?err, "failed to flush contacts during shutdown");
    }
    msink.sync.stop();
    shared.publish_sync(msink.sync.visual_state());
}

fn publish_dirty_shared(
    engine: &mut KeymapperEngine,
    shared: &Arc<SharedState>,
    last_locked: &mut bool,
    last_gate: &mut u8,
) {
    let cur_locked = engine.is_pointer_locked();
    if cur_locked != *last_locked {
        *last_locked = cur_locked;
        shared.pointer_locked.store(cur_locked, Ordering::Release);
    }
    let cur_gate = engine.gate_state() as u8;
    if cur_gate != *last_gate {
        *last_gate = cur_gate;
        shared.gate_state.store(cur_gate, Ordering::Release);
    }
    let layout_dirty = engine.take_overlay_layout_dirty();
    let active_dirty = engine.take_overlay_dirty();
    if layout_dirty {
        shared.publish_overlay_full(engine.overlay_snapshot(), engine.overlay_active_state());
    } else if active_dirty {
        shared.publish_overlay_active(engine.overlay_active_state());
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_command<S: InputSink>(
    cmd: RuntimeCommand,
    now: Instant,
    engine: &mut KeymapperEngine,
    recorder: &mut MacroRecorder,
    macro_player: &mut MacroPlayer,
    gamepad: &mut GamepadPoller,
    msink: &mut MirroringSink<S>,
    shared: &Arc<SharedState>,
    last_locked: &mut bool,
    last_gate: &mut u8,
) -> bool {
    match cmd {
        RuntimeCommand::Host(ev) => {
            if recorder.state() == RecorderState::Recording {
                capture_macro_event(recorder, &ev, &engine.viewport(), now);
            }
            if let HostInputEvent::UpdateViewport(vp) = &ev {
                msink.viewport = *vp;
                msink.sync.update_viewport(*vp);
                *shared.viewport.write() = *vp;
            }
            if let Err(err) = engine.handle_event(ev, now, msink) {
                tracing::warn!(?err, "failed to process host input event");
            }
        }
        RuntimeCommand::SetScheme { file, reply } => {
            let res = engine.replace_scheme_file(file, msink);
            if res.is_ok() {
                let _ = engine.take_overlay_layout_dirty();
                let _ = engine.take_overlay_dirty();
                shared.publish_overlay_full(engine.overlay_snapshot(), engine.overlay_active_state());
            }
            publish_dirty_shared(engine, shared, last_locked, last_gate);
            let _ = reply.send(res);
        }
        RuntimeCommand::SetSchemeAsync(file) => {
            match engine.replace_scheme_file(file, msink) {
                Ok(()) => {
                    let _ = engine.take_overlay_layout_dirty();
                    let _ = engine.take_overlay_dirty();
                    shared.publish_overlay_full(engine.overlay_snapshot(), engine.overlay_active_state());
                    publish_dirty_shared(engine, shared, last_locked, last_gate);
                }
                Err(err) => {
                    tracing::warn!(?err, "failed to apply preloaded control scheme");
                }
            }
        }
        RuntimeCommand::SetAppPackage { package, reply } => {
            let res = engine.load_app_scheme(&package, msink);
            if res.is_ok() {
                let _ = engine.take_overlay_layout_dirty();
                let _ = engine.take_overlay_dirty();
                shared.publish_overlay_full(engine.overlay_snapshot(), engine.overlay_active_state());
            }
            publish_dirty_shared(engine, shared, last_locked, last_gate);
            let _ = reply.send(res);
        }
        RuntimeCommand::SetOverlayOpacity(opacity) => {
            engine.set_overlay_opacity(opacity);
            if engine.take_overlay_layout_dirty() || engine.take_overlay_dirty() {
                shared.publish_overlay_full(engine.overlay_snapshot(), engine.overlay_active_state());
            }
        }
        RuntimeCommand::SetTargetFps(target_fps) => {
            engine.set_target_fps(target_fps);
        }
        RuntimeCommand::SetGamepadConfig(cfg) => {
            gamepad.set_config(cfg);
            *shared.connected_gamepads.write() = gamepad.connected_controllers();
        }
        RuntimeCommand::StartMacroRecording => {
            if !macro_player.is_running() {
                recorder.start(now);
                shared.recording_state.store(1, Ordering::Release);
            }
        }
        RuntimeCommand::PauseMacroRecording => {
            recorder.pause(now);
            if recorder.state() == RecorderState::Paused {
                shared.recording_state.store(2, Ordering::Release);
            }
        }
        RuntimeCommand::ResumeMacroRecording => {
            recorder.resume(now);
            if recorder.state() == RecorderState::Recording {
                shared.recording_state.store(1, Ordering::Release);
            }
        }
        RuntimeCommand::StopMacroRecording(reply) => {
            let recorded = recorder.stop();
            shared.recording_state.store(0, Ordering::Release);
            let _ = reply.send(recorded);
        }
        RuntimeCommand::StartMacroPlayback {
            script,
            library,
            reply,
        } => {
            let res = if recorder.state() != RecorderState::Idle {
                Err(InputError::MacroInvalidState(
                    "cannot start macro playback while recording",
                ))
            } else {
                let name = script.name.clone();
                let r = macro_player.start(now, &script, &library);
                if r.is_ok() {
                    msink.sync.mirror_macro_trigger(&name);
                    shared.publish_macro(macro_player.status(now));
                }
                r
            };
            let _ = reply.send(res);
        }
        RuntimeCommand::PauseMacroPlayback => {
            macro_player.pause(now);
            shared.publish_macro(macro_player.status(now));
        }
        RuntimeCommand::ResumeMacroPlayback => {
            macro_player.resume(now);
            shared.publish_macro(macro_player.status(now));
        }
        RuntimeCommand::StopMacroPlayback => {
            if let Err(err) = macro_player.stop(engine.touch_pool_mut(), msink) {
                tracing::warn!(?err, "failed to stop macro playback cleanly");
            }
            shared.publish_macro(macro_player.status(now));
        }
        RuntimeCommand::SyncStart { followers, reply } => {
            let res = msink.sync.start(followers);
            shared.publish_sync(msink.sync.visual_state());
            let _ = reply.send(res);
        }
        RuntimeCommand::SyncAttach { target, reply } => {
            let res = msink.sync.attach_follower(target);
            shared.publish_sync(msink.sync.visual_state());
            let _ = reply.send(res);
        }
        RuntimeCommand::SyncDetach(fid) => {
            msink.sync.detach_follower(&fid);
            shared.publish_sync(msink.sync.visual_state());
        }
        RuntimeCommand::SyncSetPaused(paused) => {
            msink.sync.set_paused(paused);
            shared.publish_sync(msink.sync.visual_state());
        }
        RuntimeCommand::SyncStop => {
            msink.sync.stop();
            shared.publish_sync(msink.sync.visual_state());
        }
        RuntimeCommand::SyncSetMacroEnabled(enabled) => {
            msink.sync.set_macro_sync_enabled(enabled);
        }
        RuntimeCommand::InjectMirrored(packet) => {
            let vp = engine.viewport();
            if let Some(guest_ev) = packet.to_guest_event(&vp) {
                msink.suppress_mirror = true;
                let res = match guest_ev {
                    GuestInputEvent::Touch {
                        kind,
                        slot,
                        x_px,
                        y_px,
                    } => {
                        let owner = SlotOwner::Sync { slot_hint: slot };
                        let pool = engine.touch_pool_mut();
                        match kind {
                            TouchKind::Begin => pool.begin(owner, x_px, y_px, msink).map(|_| ()),
                            TouchKind::Update => pool.update(&owner, x_px, y_px, msink).map(|_| ()),
                            TouchKind::End | TouchKind::Cancel => pool.end(&owner, msink).map(|_| ()),
                        }
                    }
                    other => msink.send(other),
                };
                msink.suppress_mirror = false;
                if let Err(err) = res {
                    tracing::warn!(?err, "failed to inject mirrored sync event");
                }
            }
        }
        RuntimeCommand::Flush(reply) => {
            publish_dirty_shared(engine, shared, last_locked, last_gate);
            if let Err(err) = msink.flush() {
                tracing::warn!(?err, "failed to flush input sink");
            }
            let _ = reply.send(());
        }
        RuntimeCommand::Shutdown => return false,
    }
    true
}

fn capture_macro_event(
    recorder: &mut MacroRecorder,
    ev: &HostInputEvent,
    vp: &ViewportGeometry,
    now: Instant,
) {
    match ev {
        HostInputEvent::MouseButton { button, down, x, y } => {
            let (nx, ny) = vp.surface_to_norm_clamped(*x, *y);
            let pb = match button {
                HostMouseButton::Left => PointerButton::Left,
                HostMouseButton::Right => PointerButton::Right,
                HostMouseButton::Middle => PointerButton::Middle,
                HostMouseButton::Aux1 => PointerButton::Aux1,
                HostMouseButton::Aux2 => PointerButton::Aux2,
            };
            recorder.record_pointer_button(now, pb, *down, nx, ny);
        }
        HostInputEvent::MouseMoveAbs { x, y } => {
            let (nx, ny) = vp.surface_to_norm_clamped(*x, *y);
            recorder.record_pointer_move(now, nx, ny);
        }
        HostInputEvent::Scroll { dy, .. } => {
            if dy.abs() > f64::EPSILON {
                recorder.record_wheel(now, (dy * 120.0).round() as i32, 50.0, 50.0);
            }
        }
        HostInputEvent::DirectTouch { id, x, y, .. } => {
            let (nx, ny) = vp.surface_to_norm_clamped(*x, *y);
            recorder.record_touch(now, (*id % 16) as u8, nx, ny);
        }
        HostInputEvent::KeyDown { key, qcode } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_str());
            recorder.record_key(now, name, true);
        }
        HostInputEvent::KeyUp { key, qcode } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_str());
            recorder.record_key(now, name, false);
        }
        HostInputEvent::KeyDownCow { key, qcode } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_ref());
            recorder.record_key(now, name, true);
        }
        HostInputEvent::KeyUpCow { key, qcode } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_ref());
            recorder.record_key(now, name, false);
        }
        HostInputEvent::KeyDownLocalized { key, qcode, .. } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_ref());
            recorder.record_key(now, name, true);
        }
        HostInputEvent::KeyUpLocalized { key, qcode, .. } => {
            let name = qcode
                .and_then(qnum_to_canonical)
                .unwrap_or(key.as_ref());
            recorder.record_key(now, name, false);
        }
        HostInputEvent::Text(text) => recorder.record_text(now, text),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use qp_core::macro_model::{MacroEventKind, MacroKind, MacroSettings};

    struct RecordingSink(Arc<Mutex<Vec<GuestInputEvent>>>);

    impl InputSink for RecordingSink {
        fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
            self.0.lock().push(event);
            Ok(())
        }
    }

    #[test]
    fn mirrored_touch_and_macro_wheel_use_disjoint_touch_pool_slots() {
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let vp = ViewportGeometry {
            guest_width: 1000,
            guest_height: 1000,
            surface_x: 0.0,
            surface_y: 0.0,
            surface_width: 1000.0,
            surface_height: 1000.0,
            ..ViewportGeometry::default()
        };
        let cfg = InputRuntimeConfig::new(
            InstanceId::default_instance(),
            qp_core::keymap::empty_passthrough_scheme_file("com.test.app"),
            vp,
        );
        let rt = InputRuntime::spawn(cfg, RecordingSink(Arc::clone(&recorded))).expect("spawn");
        let h = rt.handle();

        // Grant focus so DirectTouch is accepted alongside mirrored touch and wheel macro.
        h.send(HostInputEvent::FocusChanged(true)).expect("focus");
        // Occupy slot 0 with a direct touch contact.
        h.send(HostInputEvent::DirectTouch {
            kind: TouchKind::Begin,
            id: 0,
            x: 100.0,
            y: 100.0,
        })
        .expect("direct touch");
        // Inject a mirrored touch claiming slot 0; TouchPool must assign a distinct slot.
        h.inject_mirrored(MirroredInputEvent::Touch {
            kind: TouchKind::Begin,
            slot: 0,
            x_norm: 50.0,
            y_norm: 50.0,
        })
        .expect("mirrored touch");
        // Run a one-shot wheel macro; TouchPool must allocate a distinct slot as well.
        let wheel_macro = MacroScript {
            id: "w1".to_string(),
            name: "wheel".to_string(),
            file_stem: "wheel".to_string(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            kind: MacroKind::Single,
            events: vec![MacroEvent {
                timestamp_ms: 0,
                delta_ms: 0,
                event_type: MacroEventKind::Wheel,
                x_norm: Some(60.0),
                y_norm: Some(60.0),
                button: None,
                slot_id: None,
                wheel_delta: Some(120),
                key_name: None,
                text_payload: None,
            }],
            segments: Vec::new(),
            embedded_sources: Vec::new(),
            settings: MacroSettings::default(),
            shortcut_key: None,
            bookmarked: false,
        };
        h.start_macro_playback(wheel_macro, HashMap::new())
            .expect("start wheel macro");
        h.flush().expect("flush start");
        // Allow the worker loop iteration to tick the due macro event after processing Flush.
        thread::sleep(Duration::from_millis(15));
        h.flush().expect("flush tick");
        rt.shutdown();

        let events = recorded.lock();
        let begin_slots: Vec<u64> = events
            .iter()
            .filter_map(|e| match e {
                GuestInputEvent::Touch {
                    kind: TouchKind::Begin,
                    slot,
                    ..
                } => Some(*slot),
                _ => None,
            })
            .collect();
        assert!(begin_slots.len() >= 3, "expected 3 touch begins, got {begin_slots:?}");
        let direct_slot = begin_slots[0];
        let mirrored_slot = begin_slots[1];
        let wheel_slot = begin_slots[2];
        assert_ne!(mirrored_slot, direct_slot);
        assert_ne!(wheel_slot, direct_slot);
        assert_ne!(wheel_slot, mirrored_slot);
    }
}
