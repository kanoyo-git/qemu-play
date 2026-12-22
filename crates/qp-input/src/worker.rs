//! Dedicated ultra-low-latency input runtime thread using `crossbeam-channel`
//! and monotonic next-deadline waits (`recv` / `recv_timeout`, zero sleep polling).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, unbounded, RecvTimeoutError, Sender};
use parking_lot::{Mutex, RwLock};
use qp_core::keymap::ControlSchemeFile;
use qp_core::macro_model::{MacroEvent, MacroScript, PointerButton};
use qp_core::models::InstanceId;

use crate::engine::{InputGateState, KeymapperEngine, OverlaySnapshot, SchemeStore};
use crate::gamepad::{GamepadConfig, GamepadPollEvent, GamepadPoller, NativeGamepadEvent};
use crate::macro_engine::{MacroPlaybackStatus, MacroPlayer, MacroRecorder, RecorderState};
use crate::qkey::qnum_to_canonical;
use crate::sink::{GuestInputEvent, HostInputEvent, HostMouseButton, InputSink, ViewportGeometry};
use crate::sync::{MirroredInputEvent, SyncController, SyncRegistry, SyncTarget, SyncVisualState};
use crate::touch_pool::QEMU_MULTITOUCH_MAX_SLOTS;
use crate::InputError;

const GAMEPAD_POLL_CONNECTED: Duration = Duration::from_millis(4);
const GAMEPAD_POLL_IDLE: Duration = Duration::from_millis(250);
const PAN_COALESCE_INTERVAL: Duration = Duration::from_millis(crate::engine::PAN_STEP_INTERVAL_MS);

fn is_pan_barrier(cmd: &RuntimeCommand) -> bool {
    matches!(
        cmd,
        RuntimeCommand::Flush(_)
            | RuntimeCommand::Shutdown
            | RuntimeCommand::SetScheme { .. }
            | RuntimeCommand::SetAppPackage { .. }
            | RuntimeCommand::Host(
                HostInputEvent::FocusChanged(_)
                    | HostInputEvent::ImeActive(_)
                    | HostInputEvent::SetBypass(_)
                    | HostInputEvent::ToggleAimLock
                    | HostInputEvent::SwitchScheme(_)
                    | HostInputEvent::LoadAppScheme { .. }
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
        }
    }
}

enum RuntimeCommand {
    Host(HostInputEvent),
    SetScheme {
        file: ControlSchemeFile,
        reply: Sender<Result<(), InputError>>,
    },
    SetAppPackage {
        package: String,
        reply: Sender<Result<(), InputError>>,
    },
    SetOverlayOpacity(f32),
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
    viewport: RwLock<ViewportGeometry>,
    overlay: RwLock<OverlaySnapshot>,
    macro_status: RwLock<MacroPlaybackStatus>,
    sync_state: RwLock<SyncVisualState>,
    connected_gamepads: RwLock<Vec<(u8, String)>>,
    native_gamepad_events: Mutex<Vec<NativeGamepadEvent>>,
}

impl SharedState {
    fn publish_overlay(&self, snap: OverlaySnapshot) {
        *self.overlay.write() = snap;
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

    pub fn viewport(&self) -> ViewportGeometry {
        *self.shared.viewport.read()
    }

    pub fn overlay_snapshot(&self) -> OverlaySnapshot {
        self.shared.overlay.read().clone()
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
        std::mem::take(&mut *self.shared.native_gamepad_events.lock())
    }

    pub fn set_scheme(&self, file: ControlSchemeFile) -> Result<(), InputError> {
        let (reply, rx) = bounded(1);
        self.tx
            .send(RuntimeCommand::SetScheme { file, reply })
            .map_err(|_| InputError::ChannelClosed)?;
        rx.recv().map_err(|_| InputError::ChannelClosed)?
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
            viewport: RwLock::new(initial_vp),
            overlay: RwLock::new(initial_overlay),
            macro_status: RwLock::new(MacroPlaybackStatus::default()),
            sync_state: RwLock::new(initial_sync),
            connected_gamepads: RwLock::new(Vec::new()),
            native_gamepad_events: Mutex::new(Vec::new()),
        });

        let thread_shared = Arc::clone(&shared);
        let thread = thread::Builder::new()
            .name(format!("qp-input-{}", config.instance_id.as_str()))
            .spawn(move || {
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
    let mut pending_pan: Option<(f64, f64)> = None;
    let mut next_pan_flush_dl: Option<Instant> = None;
    let mut last_pan_sent_at: Option<Instant> = None;
    let mut pan_stat_window_start = Instant::now();
    let mut pan_stat_rel_in: u64 = 0;
    let mut pan_stat_emits: u64 = 0;
    let mut pan_stat_prev_emit: Option<Instant> = None;
    let mut pan_stat_dt_min_us: u64 = u64::MAX;
    let mut pan_stat_dt_max_us: u64 = 0;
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

        let earliest = [next_engine_dl, next_macro_dl, next_gp_dl, next_pan_flush_dl]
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
        let mut batch_pan: Option<(f64, f64)> = None;
        let debug_pan = tracing::enabled!(tracing::Level::DEBUG);
        for cmd in batch.drain(..) {
            if let RuntimeCommand::Host(HostInputEvent::MouseMoveRel { dx, dy }) = cmd {
                let (bx, by) = batch_pan.unwrap_or((0.0, 0.0));
                batch_pan = Some((bx + dx, by + dy));
                if debug_pan {
                    pan_stat_rel_in = pan_stat_rel_in.saturating_add(1);
                }
                continue;
            }
            if is_pan_barrier(&cmd) {
                if batch_pan.is_some() || pending_pan.is_some() {
                    let (px, py) = pending_pan.take().unwrap_or((0.0, 0.0));
                    let (bx, by) = batch_pan.take().unwrap_or((0.0, 0.0));
                    let (tx, ty) = (px + bx, py + by);
                    next_pan_flush_dl = None;
                    if tx != 0.0 || ty != 0.0 {
                        let _ = handle_command(
                            RuntimeCommand::Host(HostInputEvent::MouseMoveRel { dx: tx, dy: ty }),
                            batch_now,
                            &mut engine,
                            &mut recorder,
                            &mut macro_player,
                            &mut gamepad,
                            &mut msink,
                            &shared,
                        );
                        if !engine.is_pan_buffering() {
                            last_pan_sent_at = engine.active_pan_last_emit_at();
                        }
                    }
                }
            } else if let Some((bx, by)) = batch_pan.take() {
                // Non-barrier events (clicks, WASD, jump) dispatch immediately while preserving
                // pending mouse delta for the steady pan cadence.
                let (px, py) = pending_pan.unwrap_or((0.0, 0.0));
                pending_pan = Some((px + bx, py + by));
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
            );
            if !engine.is_pointer_locked() {
                pending_pan = None;
                next_pan_flush_dl = None;
                last_pan_sent_at = None;
            }
            if !running {
                break;
            }
        }

        if !running {
            break;
        }

        if batch_pan.is_some() || (pending_pan.is_some() && next_pan_flush_dl.is_none()) {
            let (px, py) = pending_pan.take().unwrap_or((0.0, 0.0));
            let (bx, by) = batch_pan.take().unwrap_or((0.0, 0.0));
            let (tx, ty) = (px + bx, py + by);
            if tx != 0.0 || ty != 0.0 {
                let can_send_now = last_pan_sent_at
                    .is_none_or(|t| batch_now.saturating_duration_since(t) >= PAN_COALESCE_INTERVAL);
                if can_send_now {
                    next_pan_flush_dl = None;
                    last_pan_sent_at = Some(batch_now);
                    if debug_pan {
                        pan_stat_emits = pan_stat_emits.saturating_add(1);
                        if let Some(prev) = pan_stat_prev_emit {
                            let dt_us = batch_now.saturating_duration_since(prev).as_micros() as u64;
                            pan_stat_dt_min_us = pan_stat_dt_min_us.min(dt_us);
                            pan_stat_dt_max_us = pan_stat_dt_max_us.max(dt_us);
                        }
                        pan_stat_prev_emit = Some(batch_now);
                    }
                    let _ = handle_command(
                        RuntimeCommand::Host(HostInputEvent::MouseMoveRel { dx: tx, dy: ty }),
                        batch_now,
                        &mut engine,
                        &mut recorder,
                        &mut macro_player,
                        &mut gamepad,
                        &mut msink,
                        &shared,
                    );
                    if !engine.is_pan_buffering() {
                        last_pan_sent_at = engine.active_pan_last_emit_at().or(last_pan_sent_at);
                    }
                } else {
                    pending_pan = Some((tx, ty));
                    if next_pan_flush_dl.is_none() {
                        let base = last_pan_sent_at.unwrap_or(batch_now);
                        next_pan_flush_dl = Some((base + PAN_COALESCE_INTERVAL).max(batch_now));
                    }
                }
            }
        }

        let tick_now = Instant::now();
        if let Some(dl) = next_pan_flush_dl {
            if tick_now >= dl {
                next_pan_flush_dl = None;
                if let Some((px, py)) = pending_pan.take() {
                    if px != 0.0 || py != 0.0 {
                        // Advance phase-locked base so timer jitter never accumulates drift.
                        let next_base = dl.max(
                            tick_now
                                .checked_sub(PAN_COALESCE_INTERVAL)
                                .unwrap_or(dl),
                        );
                        last_pan_sent_at = Some(next_base);
                        if debug_pan {
                            pan_stat_emits = pan_stat_emits.saturating_add(1);
                            if let Some(prev) = pan_stat_prev_emit {
                                let dt_us = tick_now.saturating_duration_since(prev).as_micros() as u64;
                                pan_stat_dt_min_us = pan_stat_dt_min_us.min(dt_us);
                                pan_stat_dt_max_us = pan_stat_dt_max_us.max(dt_us);
                            }
                            pan_stat_prev_emit = Some(tick_now);
                        }
                        let _ = handle_command(
                            RuntimeCommand::Host(HostInputEvent::MouseMoveRel { dx: px, dy: py }),
                            tick_now,
                            &mut engine,
                            &mut recorder,
                            &mut macro_player,
                            &mut gamepad,
                            &mut msink,
                            &shared,
                        );
                        if !engine.is_pan_buffering() {
                        last_pan_sent_at = engine.active_pan_last_emit_at().or(last_pan_sent_at);
                    }
                    }
                }
            }
        }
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
                            shared.native_gamepad_events.lock().push(native_ev);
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
        if engine.is_pointer_locked() {
            if let Some(emitted_at) = engine.active_pan_last_emit_at() {
                last_pan_sent_at = Some(
                    last_pan_sent_at.map_or(emitted_at, |prev| prev.max(emitted_at)),
                );
            }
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

        // Update atomic/snapshot state only when values actually changed.
        shared
            .pointer_locked
            .store(engine.is_pointer_locked(), Ordering::Release);
        shared
            .gate_state
            .store(engine.gate_state() as u8, Ordering::Release);
        if engine.take_overlay_dirty() {
            shared.publish_overlay(engine.overlay_snapshot());
        }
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
            shared
                .pointer_locked
                .store(engine.is_pointer_locked(), Ordering::Release);
            shared
                .gate_state
                .store(engine.gate_state() as u8, Ordering::Release);
            if engine.take_overlay_dirty() {
                shared.publish_overlay(engine.overlay_snapshot());
            }
        }
        RuntimeCommand::SetScheme { file, reply } => {
            let res = engine.replace_scheme_file(file, msink);
            if res.is_ok() {
                shared.publish_overlay(engine.overlay_snapshot());
            }
            let _ = reply.send(res);
        }
        RuntimeCommand::SetAppPackage { package, reply } => {
            let res = engine.load_app_scheme(&package, msink);
            if res.is_ok() {
                shared.publish_overlay(engine.overlay_snapshot());
            }
            let _ = reply.send(res);
        }
        RuntimeCommand::SetOverlayOpacity(opacity) => {
            engine.set_overlay_opacity(opacity);
            if engine.take_overlay_dirty() {
                shared.publish_overlay(engine.overlay_snapshot());
            }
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
                let res = msink.send(guest_ev);
                msink.suppress_mirror = false;
                if let Err(err) = res {
                    tracing::warn!(?err, "failed to inject mirrored sync event");
                }
            }
        }
        RuntimeCommand::Flush(reply) => {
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
        HostInputEvent::Text(text) => recorder.record_text(now, text),
        _ => {}
    }
}
