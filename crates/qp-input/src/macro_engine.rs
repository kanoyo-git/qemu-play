//! Macro recorder, non-blocking playback engine (all loop modes, speeds, pause/resume/stop,
//! composite flattening, restart timer), and persistent JSON library CRUD.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use qp_core::config::{load_json, save_json};
use qp_core::macro_model::{
    flatten_composite, is_forbidden_macro_key, next_unique_name, validate_macro_name,
    validate_macro_settings, validate_macro_shortcut, CompositeSegment, MacroEvent, MacroEventKind,
    MacroKind, MacroLoopMode, MacroScript, MacroSettings, MacroSpeed, PointerButton,
    MAX_BOOKMARKED_MACROS,
};
use qp_core::paths::{sanitize_filename, AppPaths};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::qkey::{canonical_name_to_qnum, normalize_binding_token};
use crate::sink::{GuestInputEvent, TouchKind, ViewportGeometry, InputSink};
use crate::touch_pool::{SlotOwner, TouchPool};
use crate::InputError;

const DEFAULT_MACRO_HOLD_MS: u64 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    Idle,
    Recording,
    Paused,
}

/// Monotonic macro recorder that subtracts paused wall durations from recorded timestamps
/// and skips idle cursor movement while the primary button is released.
pub struct MacroRecorder {
    state: RecorderState,
    started_at: Option<Instant>,
    paused_at: Option<Instant>,
    paused_total: Duration,
    last_event_ms: u64,
    primary_held: bool,
    events: Vec<MacroEvent>,
}

impl Default for MacroRecorder {
    fn default() -> Self {
        Self::new()
    }
}

impl MacroRecorder {
    pub fn new() -> Self {
        Self {
            state: RecorderState::Idle,
            started_at: None,
            paused_at: None,
            paused_total: Duration::ZERO,
            last_event_ms: 0,
            primary_held: false,
            events: Vec::new(),
        }
    }

    pub fn state(&self) -> RecorderState {
        self.state
    }

    pub fn start(&mut self, now: Instant) {
        self.state = RecorderState::Recording;
        self.started_at = Some(now);
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
        self.last_event_ms = 0;
        self.primary_held = false;
        self.events.clear();
    }

    pub fn pause(&mut self, now: Instant) {
        if self.state == RecorderState::Recording {
            self.state = RecorderState::Paused;
            self.paused_at = Some(now);
        }
    }

    pub fn resume(&mut self, now: Instant) {
        if self.state == RecorderState::Paused {
            if let Some(p) = self.paused_at.take() {
                self.paused_total += now.saturating_duration_since(p);
            }
            self.state = RecorderState::Recording;
        }
    }

    /// Stops recording and returns `None` when zero events were captured (empty-recording guard).
    pub fn stop(&mut self) -> Option<Vec<MacroEvent>> {
        if self.state == RecorderState::Idle {
            return None;
        }
        self.state = RecorderState::Idle;
        self.started_at = None;
        self.paused_at = None;
        self.paused_total = Duration::ZERO;
        self.primary_held = false;
        if self.events.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.events))
        }
    }

    /// Elapsed active recording duration in milliseconds (excludes paused spans).
    pub fn elapsed_ms(&self, now: Instant) -> u64 {
        let Some(start) = self.started_at else {
            return 0;
        };
        let effective_now = self.paused_at.unwrap_or(now);
        effective_now
            .saturating_duration_since(start)
            .saturating_sub(self.paused_total)
            .as_millis() as u64
    }

    /// Formats elapsed recording time as `MM:SS:cc` (centiseconds).
    pub fn elapsed_formatted(&self, now: Instant) -> String {
        format_mm_ss_cc(self.elapsed_ms(now))
    }

    pub fn record_pointer_button(
        &mut self,
        now: Instant,
        button: PointerButton,
        down: bool,
        x_norm: f64,
        y_norm: f64,
    ) {
        if self.state != RecorderState::Recording {
            return;
        }
        let kind = match (button, down) {
            (PointerButton::Left, true) => {
                self.primary_held = true;
                MacroEventKind::PointerDown
            }
            (PointerButton::Left, false) => {
                self.primary_held = false;
                MacroEventKind::PointerUp
            }
            (PointerButton::Right, true) => MacroEventKind::SecondaryDown,
            (PointerButton::Right, false) => MacroEventKind::SecondaryUp,
            (_, true) => MacroEventKind::PointerDown,
            (_, false) => MacroEventKind::PointerUp,
        };
        self.push_event(
            now,
            kind,
            Some(x_norm.clamp(0.0, 100.0) as f32),
            Some(y_norm.clamp(0.0, 100.0) as f32),
            Some(button),
            Some(0),
            None,
            None,
            None,
        );
    }

    pub fn record_pointer_move(&mut self, now: Instant, x_norm: f64, y_norm: f64) {
        if self.state != RecorderState::Recording || !self.primary_held {
            return;
        }
        self.push_event(
            now,
            MacroEventKind::PointerMove,
            Some(x_norm.clamp(0.0, 100.0) as f32),
            Some(y_norm.clamp(0.0, 100.0) as f32),
            Some(PointerButton::Left),
            Some(0),
            None,
            None,
            None,
        );
    }

    pub fn record_wheel(&mut self, now: Instant, delta: i32, x_norm: f64, y_norm: f64) {
        if self.state != RecorderState::Recording {
            return;
        }
        self.push_event(
            now,
            MacroEventKind::Wheel,
            Some(x_norm.clamp(0.0, 100.0) as f32),
            Some(y_norm.clamp(0.0, 100.0) as f32),
            None,
            None,
            Some(delta),
            None,
            None,
        );
    }

    pub fn record_touch(&mut self, now: Instant, slot_id: u8, x_norm: f64, y_norm: f64) {
        if self.state != RecorderState::Recording {
            return;
        }
        self.push_event(
            now,
            MacroEventKind::Touch,
            Some(x_norm.clamp(0.0, 100.0) as f32),
            Some(y_norm.clamp(0.0, 100.0) as f32),
            None,
            Some(slot_id),
            None,
            None,
            None,
        );
    }

    pub fn record_key(&mut self, now: Instant, key_name: &str, down: bool) {
        if self.state != RecorderState::Recording {
            return;
        }
        let kind = if down {
            MacroEventKind::KeyDown
        } else {
            MacroEventKind::KeyUp
        };
        self.push_event(
            now,
            kind,
            None,
            None,
            None,
            None,
            None,
            Some(key_name.to_string()),
            None,
        );
    }

    pub fn record_text(&mut self, now: Instant, text: &str) {
        if self.state != RecorderState::Recording || text.is_empty() {
            return;
        }
        self.push_event(
            now,
            MacroEventKind::Text,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(text.to_string()),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn push_event(
        &mut self,
        now: Instant,
        event_type: MacroEventKind,
        x_norm: Option<f32>,
        y_norm: Option<f32>,
        button: Option<PointerButton>,
        slot_id: Option<u8>,
        wheel_delta: Option<i32>,
        key_name: Option<String>,
        text_payload: Option<String>,
    ) {
        let ts = self.elapsed_ms(now);
        let delta = ts.saturating_sub(self.last_event_ms);
        self.last_event_ms = ts;
        self.events.push(MacroEvent {
            timestamp_ms: ts,
            delta_ms: delta,
            event_type,
            x_norm,
            y_norm,
            button,
            slot_id,
            wheel_delta,
            key_name,
            text_payload,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackState {
    #[default]
    Idle,
    Playing,
    Paused,
    WaitingInterval,
}

/// Snapshot exposed to the top-bar playback status pill and Macro Manager rows.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MacroPlaybackStatus {
    pub state: PlaybackState,
    pub macro_id: Option<String>,
    pub macro_name: Option<String>,
    pub loop_mode: MacroLoopMode,
    pub current_iteration: u32,
    pub total_iterations: Option<u32>,
    pub elapsed_ms: u64,
    pub restart_requested: bool,
}

struct ActivePlayback {
    id: String,
    name: String,
    events: Vec<MacroEvent>,
    settings: MacroSettings,
    speed: f64,
    started_at: Instant,
    iteration_started_at: Instant,
    interval_until: Option<Instant>,
    restart_at: Option<Instant>,
    paused_at: Option<Instant>,
    paused_total: Duration,
    cursor: usize,
    iteration: u32,
    pending_touch_release: Vec<(u8, Instant)>,
    held_keys: HashSet<u32>,
    held_slots: HashSet<u8>,
    restart_requested: bool,
}

/// Non-blocking deadline-driven macro player supporting live pause, resume, stop,
/// composite macros, all 3 loop modes, 9 speed multipliers, and restart timers.
pub struct MacroPlayer {
    active: Option<ActivePlayback>,
    last_restart_requested: bool,
}

impl Default for MacroPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl MacroPlayer {
    pub fn new() -> Self {
        Self {
            active: None,
            last_restart_requested: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }

    pub fn is_paused(&self) -> bool {
        self.active.as_ref().is_some_and(|a| a.paused_at.is_some())
    }

    pub fn take_restart_request(&mut self) -> bool {
        let req = self.last_restart_requested;
        self.last_restart_requested = false;
        req
    }

    /// Starts executing a single or composite macro script.
    /// Rejects concurrent execution per instance (`MacroAlreadyRunning`).
    pub fn start(
        &mut self,
        now: Instant,
        script: &MacroScript,
        library: &HashMap<String, MacroScript>,
    ) -> Result<(), InputError> {
        if let Some(active) = &self.active {
            return Err(InputError::MacroAlreadyRunning(active.name.clone()));
        }
        validate_macro_settings(&script.settings)?;

        let events = match script.kind {
            MacroKind::Single => script.events.clone(),
            MacroKind::Composite => flatten_composite(script, library)?,
        };
        let speed = (script.settings.speed.as_f32() as f64).max(0.5);
        let restart_at = if script.settings.restart_instance_enabled {
            Some(now + Duration::from_secs((script.settings.restart_after_minutes as u64) * 60))
        } else {
            None
        };

        self.last_restart_requested = false;
        self.active = Some(ActivePlayback {
            id: script.id.clone(),
            name: script.name.clone(),
            events,
            settings: script.settings.clone(),
            speed,
            started_at: now,
            iteration_started_at: now,
            interval_until: None,
            restart_at,
            paused_at: None,
            paused_total: Duration::ZERO,
            cursor: 0,
            iteration: 1,
            pending_touch_release: Vec::new(),
            held_keys: HashSet::new(),
            held_slots: HashSet::new(),
            restart_requested: false,
        });
        Ok(())
    }

    /// Suspends the playback cursor and freezes duration, loop-interval, and restart timers.
    pub fn pause(&mut self, now: Instant) {
        if let Some(active) = self.active.as_mut() {
            if active.paused_at.is_none() {
                active.paused_at = Some(now);
            }
        }
    }

    /// Resumes playback, shifting every internal deadline forward by the paused wall duration.
    pub fn resume(&mut self, now: Instant) {
        if let Some(active) = self.active.as_mut() {
            if let Some(paused_at) = active.paused_at.take() {
                let delta = now.saturating_duration_since(paused_at);
                active.paused_total += delta;
                active.iteration_started_at += delta;
                if let Some(until) = active.interval_until.as_mut() {
                    *until += delta;
                }
                if let Some(restart) = active.restart_at.as_mut() {
                    *restart += delta;
                }
                for (_, rel_at) in &mut active.pending_touch_release {
                    *rel_at += delta;
                }
            }
        }
    }

    /// Stops playback immediately and releases any macro-held touch slots and keys.
    pub fn stop(&mut self, pool: &mut TouchPool, sink: &mut dyn InputSink) -> Result<(), InputError> {
        if let Some(active) = self.active.take() {
            release_active_contacts(active, pool, sink)?;
        }
        Ok(())
    }

    /// Returns the next monotonic wake-up deadline so the worker thread sleeps with zero polling.
    pub fn next_deadline(&self) -> Option<Instant> {
        let active = self.active.as_ref()?;
        if active.paused_at.is_some() {
            return None;
        }
        let mut best: Option<Instant> = active.restart_at;
        let mut consider = |t: Instant| {
            if best.is_none_or(|b| t < b) {
                best = Some(t);
            }
        };

        for (_, rel_at) in &active.pending_touch_release {
            consider(*rel_at);
        }
        if active.settings.loop_mode == MacroLoopMode::Duration {
            let dur_end = active.started_at
                + active.paused_total
                + Duration::from_secs(active.settings.duration_seconds as u64);
            consider(dur_end);
        }
        if let Some(until) = active.interval_until {
            consider(until);
        } else if let Some(ev) = active.events.get(active.cursor) {
            let scaled_us = ((ev.timestamp_ms as f64) * 1000.0 / active.speed).floor() as u64;
            consider(active.iteration_started_at + Duration::from_micros(scaled_us));
        }
        best
    }

    /// Advances playback up to `now`. Returns `true` if state or completion changed.
    pub fn tick(
        &mut self,
        now: Instant,
        viewport: &ViewportGeometry,
        pool: &mut TouchPool,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        if active.paused_at.is_some() {
            return Ok(false);
        }

        // Check periodic instance restart timer first.
        if let Some(restart_at) = active.restart_at {
            if now >= restart_at {
                active.restart_requested = true;
                self.last_restart_requested = true;
                let done = self.active.take().expect("active checked");
                release_active_contacts(done, pool, sink)?;
                return Ok(true);
            }
        }

        // Flush scheduled synthetic touch releases (from discrete `Touch` events).
        let mut due_slots = Vec::new();
        active.pending_touch_release.retain(|(slot, rel_at)| {
            if now >= *rel_at {
                due_slots.push(*slot);
                false
            } else {
                true
            }
        });
        for slot in due_slots {
            pool.end(&SlotOwner::Macro { slot_hint: slot }, sink)?;
            active.held_slots.remove(&slot);
        }

        // Check duration limit expiration.
        if active.settings.loop_mode == MacroLoopMode::Duration {
            let elapsed = now
                .saturating_duration_since(active.started_at)
                .saturating_sub(active.paused_total);
            if elapsed >= Duration::from_secs(active.settings.duration_seconds as u64) {
                let done = self.active.take().expect("active checked");
                release_active_contacts(done, pool, sink)?;
                return Ok(true);
            }
        }

        // Waiting between loop iterations.
        if let Some(until) = active.interval_until {
            if now < until {
                return Ok(false);
            }
            active.interval_until = None;
            active.cursor = 0;
            active.iteration = active.iteration.saturating_add(1);
            active.iteration_started_at = now;
        }

        // Empty script guard: still honor duration/count cleanly without spinning.
        if active.events.is_empty() {
            return self.finish_iteration(now, pool, sink);
        }

        // Dispatch all due events in chronological order.
        let mut state_changed = false;
        while let Some(ev) = active.events.get(active.cursor) {
            let scaled_us = ((ev.timestamp_ms as f64) * 1000.0 / active.speed).floor() as u64;
            let target = active.iteration_started_at + Duration::from_micros(scaled_us);
            if now < target {
                break;
            }
            let event = ev.clone();
            active.cursor += 1;
            state_changed = true;
            dispatch_macro_event(active, &event, now, viewport, pool, sink)?;
        }

        if active.cursor >= active.events.len() {
            let finished = self.finish_iteration(now, pool, sink)?;
            return Ok(state_changed || finished);
        }

        Ok(state_changed)
    }

    pub fn status(&self, now: Instant) -> MacroPlaybackStatus {
        let Some(active) = &self.active else {
            return MacroPlaybackStatus {
                restart_requested: self.last_restart_requested,
                ..MacroPlaybackStatus::default()
            };
        };
        let state = if active.paused_at.is_some() {
            PlaybackState::Paused
        } else if active.interval_until.is_some() {
            PlaybackState::WaitingInterval
        } else {
            PlaybackState::Playing
        };
        let effective_now = active.paused_at.unwrap_or(now);
        let elapsed_ms = effective_now
            .saturating_duration_since(active.started_at)
            .saturating_sub(active.paused_total)
            .as_millis() as u64;
        let total_iterations = match active.settings.loop_mode {
            MacroLoopMode::Count => Some(active.settings.loop_count.max(1)),
            MacroLoopMode::Duration | MacroLoopMode::Infinite => None,
        };
        MacroPlaybackStatus {
            state,
            macro_id: Some(active.id.clone()),
            macro_name: Some(active.name.clone()),
            loop_mode: active.settings.loop_mode,
            current_iteration: active.iteration,
            total_iterations,
            elapsed_ms,
            restart_requested: active.restart_requested || self.last_restart_requested,
        }
    }

    fn finish_iteration(
        &mut self,
        now: Instant,
        pool: &mut TouchPool,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let Some(active) = self.active.as_mut() else {
            return Ok(false);
        };
        let should_stop = match active.settings.loop_mode {
            MacroLoopMode::Count => active.iteration >= active.settings.loop_count.max(1),
            MacroLoopMode::Duration => {
                let elapsed = now
                    .saturating_duration_since(active.started_at)
                    .saturating_sub(active.paused_total);
                elapsed >= Duration::from_secs(active.settings.duration_seconds as u64)
            }
            MacroLoopMode::Infinite => false,
        };

        if should_stop {
            let done = self.active.take().expect("active checked");
            release_active_contacts(done, pool, sink)?;
            return Ok(true);
        }

        // Release contacts cleanly between loop iterations.
        for slot in active.held_slots.drain() {
            pool.end(&SlotOwner::Macro { slot_hint: slot }, sink)?;
        }
        active.pending_touch_release.clear();
        for qcode in active.held_keys.drain() {
            sink.send(GuestInputEvent::Key { qcode, down: false })?;
        }

        let interval = active.settings.loop_interval_seconds as u64;
        if interval > 0 {
            active.interval_until = Some(now + Duration::from_secs(interval));
        } else {
            active.cursor = 0;
            active.iteration = active.iteration.saturating_add(1);
            active.iteration_started_at = now;
            if active.events.is_empty() && active.settings.loop_mode == MacroLoopMode::Infinite {
                // Prevent a tight spin when replaying an empty infinite macro.
                active.interval_until = Some(now + Duration::from_millis(50));
            }
        }
        Ok(true)
    }
}

fn dispatch_macro_event(
    active: &mut ActivePlayback,
    ev: &MacroEvent,
    now: Instant,
    viewport: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let slot_hint = ev.slot_id.unwrap_or(0);
    let owner = SlotOwner::Macro { slot_hint };
    match ev.event_type {
        MacroEventKind::PointerDown | MacroEventKind::SecondaryDown => {
            let (x_px, y_px) = viewport.norm_to_guest_px(
                ev.x_norm.unwrap_or(50.0) as f64,
                ev.y_norm.unwrap_or(50.0) as f64,
            );
            pool.begin(owner, x_px, y_px, sink)?;
            active.held_slots.insert(slot_hint);
        }
        MacroEventKind::PointerMove => {
            let (x_px, y_px) = viewport.norm_to_guest_px(
                ev.x_norm.unwrap_or(50.0) as f64,
                ev.y_norm.unwrap_or(50.0) as f64,
            );
            pool.update(&owner, x_px, y_px, sink)?;
        }
        MacroEventKind::PointerUp | MacroEventKind::SecondaryUp => {
            if let (Some(xn), Some(yn)) = (ev.x_norm, ev.y_norm) {
                let (x_px, y_px) = viewport.norm_to_guest_px(xn as f64, yn as f64);
                pool.end_at(&owner, x_px, y_px, sink)?;
            } else {
                pool.end(&owner, sink)?;
            }
            active.held_slots.remove(&slot_hint);
        }
        MacroEventKind::Touch => {
            let (x_px, y_px) = viewport.norm_to_guest_px(
                ev.x_norm.unwrap_or(50.0) as f64,
                ev.y_norm.unwrap_or(50.0) as f64,
            );
            pool.begin(owner, x_px, y_px, sink)?;
            active.held_slots.insert(slot_hint);
            active
                .pending_touch_release
                .push((slot_hint, now + Duration::from_millis(DEFAULT_MACRO_HOLD_MS)));
        }
        MacroEventKind::Wheel => {
            let delta = ev.wheel_delta.unwrap_or(0) as f64;
            if delta.abs() > 0.0 {
                let cx = ev.x_norm.unwrap_or(50.0) as f64;
                let cy = ev.y_norm.unwrap_or(50.0) as f64;
                let shift = (delta.signum() * 12.0).clamp(-30.0, 30.0);
                let (sx, sy) = viewport.norm_to_guest_px(cx, cy);
                let (ex, ey) = viewport.norm_to_guest_px(cx, (cy - shift).clamp(0.0, 100.0));
                sink.send(GuestInputEvent::Touch {
                    kind: TouchKind::Begin,
                    slot: 0,
                    x_px: sx,
                    y_px: sy,
                })?;
                sink.send(GuestInputEvent::Touch {
                    kind: TouchKind::Update,
                    slot: 0,
                    x_px: ex,
                    y_px: ey,
                })?;
                sink.send(GuestInputEvent::Touch {
                    kind: TouchKind::End,
                    slot: 0,
                    x_px: ex,
                    y_px: ey,
                })?;
            }
        }
        MacroEventKind::KeyDown => {
            if let Some(name) = ev.key_name.as_deref() {
                if let Some(qcode) = canonical_name_to_qnum(name) {
                    active.held_keys.insert(qcode);
                    sink.send(GuestInputEvent::Key { qcode, down: true })?;
                }
            }
        }
        MacroEventKind::KeyUp => {
            if let Some(name) = ev.key_name.as_deref() {
                if let Some(qcode) = canonical_name_to_qnum(name) {
                    active.held_keys.remove(&qcode);
                    sink.send(GuestInputEvent::Key { qcode, down: false })?;
                }
            }
        }
        MacroEventKind::Text => {
            if let Some(payload) = ev.text_payload.as_ref() {
                sink.send(GuestInputEvent::Text(payload.clone()))?;
            }
        }
        MacroEventKind::Wait => {}
    }
    Ok(())
}

fn release_active_contacts(
    active: ActivePlayback,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    pool.release_matching(|o| o.is_macro(), sink)?;
    for qcode in active.held_keys {
        sink.send(GuestInputEvent::Key { qcode, down: false })?;
    }
    Ok(())
}

/// Formats milliseconds as `MM:SS:cc`.
pub fn format_mm_ss_cc(ms: u64) -> String {
    let total_cs = ms / 10;
    let cs = total_cs % 100;
    let total_s = total_cs / 100;
    let s = total_s % 60;
    let m = total_s / 60;
    format!("{m:02}:{s:02}:{cs:02}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportConflictPolicy {
    Replace,
    RenameAuto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompositeImportPolicy {
    ImportAll,
    ImportUnified,
}

/// Persistent JSON macro library enforcing naming, singleton auto-run, bookmark limits,
/// dependency-safe rename/delete, merge/unify, and import/export guards.
pub struct MacroLibrary {
    dir: PathBuf,
    macros: Vec<MacroScript>,
}

impl MacroLibrary {
    pub fn from_paths(paths: &AppPaths) -> Self {
        Self::new(paths.macros_dir())
    }

    pub fn new(macros_dir: PathBuf) -> Self {
        Self {
            dir: macros_dir,
            macros: Vec::new(),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn scripts(&self) -> &[MacroScript] {
        &self.macros
    }

    pub fn map_by_lowercase_name(&self) -> HashMap<String, MacroScript> {
        self.macros
            .iter()
            .map(|m| (m.name.to_ascii_lowercase(), m.clone()))
            .collect()
    }

    pub fn find_by_name(&self, name: &str) -> Option<&MacroScript> {
        self.macros
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(name.trim()))
    }

    pub fn auto_run_macro(&self) -> Option<&MacroScript> {
        self.macros.iter().find(|m| m.settings.run_on_instance_start)
    }

    /// Loads all `*.json` macros from disk, enforcing the `run_on_instance_start` singleton
    /// and sorting newest-first by `created_at`.
    pub fn load_all(&mut self) -> Result<&[MacroScript], InputError> {
        fs::create_dir_all(&self.dir).map_err(|source| InputError::Io {
            path: self.dir.clone(),
            source,
        })?;
        let mut loaded = Vec::new();
        for entry in fs::read_dir(&self.dir).map_err(|source| InputError::Io {
            path: self.dir.clone(),
            source,
        })? {
            let entry = entry.map_err(|source| InputError::Io {
                path: self.dir.clone(),
                source,
            })?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            match load_json::<MacroScript>(&path) {
                Ok(doc) => loaded.push(doc),
                Err(err) => {
                    tracing::warn!(?err, path = %path.display(), "skipping unreadable macro file");
                }
            }
        }

        loaded.sort_by(|a, b| b.created_at.cmp(&a.created_at));

        // Enforce singleton `run_on_instance_start` on load (keep first, clear and resave extras).
        let mut auto_run_seen = false;
        for doc in &mut loaded {
            if doc.settings.run_on_instance_start {
                if auto_run_seen {
                    doc.settings.run_on_instance_start = false;
                    let path = self.script_path(&doc.file_stem);
                    save_json(&path, doc)?;
                } else {
                    auto_run_seen = true;
                }
            }
        }

        self.macros = loaded;
        Ok(&self.macros)
    }

    /// Creates and persists a newly recorded macro with unique default name and compact timestamp.
    pub fn create_recorded(&mut self, events: Vec<MacroEvent>) -> Result<MacroScript, InputError> {
        let existing: Vec<&str> = self.macros.iter().map(|m| m.name.as_str()).collect();
        let name = next_unique_name("Macro", &existing);
        let stem = sanitize_filename(&name);
        let doc = MacroScript {
            id: Uuid::new_v4().to_string(),
            name,
            file_stem: stem,
            created_at: Utc::now().format("%Y%m%dT%H%M%S").to_string(),
            kind: MacroKind::Single,
            events,
            segments: Vec::new(),
            embedded_sources: Vec::new(),
            settings: MacroSettings::default(),
            shortcut_key: None,
            bookmarked: false,
        };
        self.save(doc.clone())?;
        Ok(doc)
    }

    /// Validates and atomically persists a macro script, enforcing name uniqueness, bookmark cap,
    /// and singleton `run_on_instance_start`.
    pub fn save(&mut self, mut script: MacroScript) -> Result<PathBuf, InputError> {
        let other_names: Vec<&str> = self
            .macros
            .iter()
            .filter(|m| m.id != script.id)
            .map(|m| m.name.as_str())
            .collect();
        validate_macro_name(&script.name, &other_names)?;
        validate_macro_settings(&script.settings)?;
        if let Some(ref key) = script.shortcut_key {
            validate_macro_shortcut(key)?;
        }

        let existing_bookmarks = self
            .macros
            .iter()
            .filter(|m| m.id != script.id && m.bookmarked)
            .count();
        if script.bookmarked && existing_bookmarks >= MAX_BOOKMARKED_MACROS {
            return Err(InputError::TooManyBookmarks {
                max: MAX_BOOKMARKED_MACROS,
            });
        }

        if script.file_stem.trim().is_empty() {
            script.file_stem = sanitize_filename(&script.name);
        }

        // Clear any previous singleton auto-run macro before saving the new one.
        if script.settings.run_on_instance_start {
            let prev_ids: Vec<String> = self
                .macros
                .iter()
                .filter(|m| m.id != script.id && m.settings.run_on_instance_start)
                .map(|m| m.id.clone())
                .collect();
            for pid in prev_ids {
                if let Some(prev) = self.macros.iter_mut().find(|m| m.id == pid) {
                    prev.settings.run_on_instance_start = false;
                    let ppath = self.dir.join(format!("{}.json", prev.file_stem));
                    save_json(&ppath, prev)?;
                }
            }
        }

        let path = self.script_path(&script.file_stem);
        save_json(&path, &script)?;

        if let Some(slot) = self.macros.iter_mut().find(|m| m.id == script.id) {
            *slot = script;
        } else {
            self.macros.push(script);
        }
        self.macros.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        Ok(path)
    }

    /// Renames a macro on disk and updates all composite parent segment references.
    pub fn rename(&mut self, old_name: &str, new_name: &str) -> Result<(), InputError> {
        let idx = self
            .macros
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(old_name.trim()))
            .ok_or_else(|| InputError::MacroNotFound(old_name.to_string()))?;
        let others: Vec<&str> = self
            .macros
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, m)| m.name.as_str())
            .collect();
        validate_macro_name(new_name, &others)?;

        let old_stem = self.macros[idx].file_stem.clone();
        let old_canonical = self.macros[idx].name.clone();
        let new_trimmed = new_name.trim().to_string();
        let new_stem = sanitize_filename(&new_trimmed);
        let old_path = self.script_path(&old_stem);
        let new_path = self.script_path(&new_stem);

        if old_path != new_path && old_path.exists() {
            fs::rename(&old_path, &new_path).map_err(|source| InputError::Io {
                path: new_path.clone(),
                source,
            })?;
        }

        self.macros[idx].name = new_trimmed.clone();
        self.macros[idx].file_stem = new_stem;
        let updated = self.macros[idx].clone();
        save_json(&new_path, &updated)?;

        // Update references in parent composite macros.
        for i in 0..self.macros.len() {
            if self.macros[i].kind != MacroKind::Composite {
                continue;
            }
            let mut touched = false;
            for seg in &mut self.macros[i].segments {
                for r in &mut seg.macro_names {
                    if r.eq_ignore_ascii_case(&old_canonical) {
                        *r = new_trimmed.clone();
                        touched = true;
                    }
                }
            }
            for emb in &mut self.macros[i].embedded_sources {
                if emb.name.eq_ignore_ascii_case(&old_canonical) {
                    emb.name = new_trimmed.clone();
                    touched = true;
                }
            }
            if touched {
                let ppath = self.script_path(&self.macros[i].file_stem);
                save_json(&ppath, &self.macros[i])?;
            }
        }
        Ok(())
    }

    /// Deletes a macro. Any composite parent referencing it is flattened into a standalone
    /// single recording first so no broken segment links remain.
    pub fn delete(&mut self, name: &str) -> Result<Vec<String>, InputError> {
        let target_idx = self
            .macros
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(name.trim()))
            .ok_or_else(|| InputError::MacroNotFound(name.to_string()))?;
        let target_name = self.macros[target_idx].name.clone();
        let target_stem = self.macros[target_idx].file_stem.clone();
        let lookup = self.map_by_lowercase_name();

        let mut flattened_parents = Vec::new();
        for i in 0..self.macros.len() {
            if i == target_idx || self.macros[i].kind != MacroKind::Composite {
                continue;
            }
            let references_target = self.macros[i]
                .segments
                .iter()
                .any(|seg| seg.macro_names.iter().any(|n| n.eq_ignore_ascii_case(&target_name)));
            if references_target {
                let events = flatten_composite(&self.macros[i], &lookup)?;
                self.macros[i].kind = MacroKind::Single;
                self.macros[i].events = events;
                self.macros[i].segments.clear();
                self.macros[i].embedded_sources.clear();
                let ppath = self.script_path(&self.macros[i].file_stem);
                save_json(&ppath, &self.macros[i])?;
                flattened_parents.push(self.macros[i].name.clone());
            }
        }

        let target_path = self.script_path(&target_stem);
        if target_path.exists() {
            fs::remove_file(&target_path).map_err(|source| InputError::Io {
                path: target_path,
                source,
            })?;
        }
        self.macros.remove(target_idx);
        Ok(flattened_parents)
    }

    /// Creates and saves a composite macro combining ordered segments, rejecting missing
    /// sources and DAG cycles.
    pub fn merge(
        &mut self,
        name: &str,
        segments: Vec<CompositeSegment>,
        settings: MacroSettings,
    ) -> Result<MacroScript, InputError> {
        let lookup = self.map_by_lowercase_name();
        let mut embedded = Vec::new();
        let mut seen_emb = HashSet::new();

        for seg in &segments {
            if seg.loop_count == 0 {
                return Err(InputError::Macro(
                    qp_core::macro_model::MacroError::LoopCountZero,
                ));
            }
            for ref_name in &seg.macro_names {
                if ref_name.eq_ignore_ascii_case(name.trim()) {
                    return Err(InputError::MacroCycleDetected(ref_name.clone()));
                }
                let src = lookup
                    .get(&ref_name.to_ascii_lowercase())
                    .ok_or_else(|| InputError::MacroNotFound(ref_name.clone()))?;
                if seen_emb.insert(src.name.to_ascii_lowercase()) {
                    embedded.push(src.clone());
                }
            }
        }

        let comp = MacroScript {
            id: Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            file_stem: sanitize_filename(name.trim()),
            created_at: Utc::now().format("%Y%m%dT%H%M%S").to_string(),
            kind: MacroKind::Composite,
            events: Vec::new(),
            segments,
            embedded_sources: embedded,
            settings,
            shortcut_key: None,
            bookmarked: false,
        };
        // Dry-run flatten to verify no transitive missing links or cycles.
        let _ = flatten_composite(&comp, &lookup)?;
        self.save(comp.clone())?;
        Ok(comp)
    }

    /// Permanently flattens a composite macro into a standalone single-event recording.
    pub fn unify(&mut self, name: &str) -> Result<MacroScript, InputError> {
        let lookup = self.map_by_lowercase_name();
        let idx = self
            .macros
            .iter()
            .position(|m| m.name.eq_ignore_ascii_case(name.trim()))
            .ok_or_else(|| InputError::MacroNotFound(name.to_string()))?;
        let events = flatten_composite(&self.macros[idx], &lookup)?;
        self.macros[idx].kind = MacroKind::Single;
        self.macros[idx].events = events;
        self.macros[idx].segments.clear();
        self.macros[idx].embedded_sources.clear();
        let updated = self.macros[idx].clone();
        let path = self.script_path(&updated.file_stem);
        save_json(&path, &updated)?;
        Ok(updated)
    }

    /// Exports selected macros as self-contained JSON files (embedding composite dependencies).
    pub fn export(&self, names: &[&str], dest_dir: &Path) -> Result<Vec<PathBuf>, InputError> {
        fs::create_dir_all(dest_dir).map_err(|source| InputError::Io {
            path: dest_dir.to_path_buf(),
            source,
        })?;
        let lookup = self.map_by_lowercase_name();
        let mut written = Vec::new();
        for name in names {
            let mut doc = self
                .find_by_name(name)
                .ok_or_else(|| InputError::MacroNotFound((*name).to_string()))?
                .clone();
            if doc.kind == MacroKind::Composite {
                doc.embedded_sources = collect_dependencies(&doc, &lookup);
            }
            let out_path = dest_dir.join(format!("{}.json", doc.file_stem));
            save_json(&out_path, &doc)?;
            written.push(out_path);
        }
        Ok(written)
    }

    /// Imports an external macro JSON file, rejecting self-import from the active library dir.
    pub fn import(
        &mut self,
        src_file: &Path,
        conflict: ImportConflictPolicy,
        composite_policy: CompositeImportPolicy,
    ) -> Result<MacroScript, InputError> {
        let canon_src = src_file
            .canonicalize()
            .unwrap_or_else(|_| src_file.to_path_buf());
        let canon_dir = self.dir.canonicalize().unwrap_or_else(|_| self.dir.clone());
        if canon_src.starts_with(&canon_dir) {
            return Err(InputError::SelfImportRejected(src_file.to_path_buf()));
        }

        let mut doc: MacroScript = load_json(src_file)?;
        validate_macro_settings(&doc.settings)?;

        if doc.kind == MacroKind::Composite {
            match composite_policy {
                CompositeImportPolicy::ImportUnified => {
                    let lookup = self.map_by_lowercase_name();
                    let events = flatten_composite(&doc, &lookup)?;
                    doc.kind = MacroKind::Single;
                    doc.events = events;
                    doc.segments.clear();
                    doc.embedded_sources.clear();
                }
                CompositeImportPolicy::ImportAll => {
                    let sources = std::mem::take(&mut doc.embedded_sources);
                    for mut src in sources {
                        if self.find_by_name(&src.name).is_none() {
                            src.id = Uuid::new_v4().to_string();
                            src.file_stem = sanitize_filename(&src.name);
                            self.save(src)?;
                        }
                    }
                }
            }
        }

        // Resolve name collisions.
        if let Some(existing_id) = self.find_by_name(&doc.name).map(|m| m.id.clone()) {
            match conflict {
                ImportConflictPolicy::Replace => {
                    doc.id = existing_id;
                }
                ImportConflictPolicy::RenameAuto => {
                    let existing: Vec<&str> = self.macros.iter().map(|m| m.name.as_str()).collect();
                    doc.name = next_unique_name(&doc.name, &existing);
                    doc.id = Uuid::new_v4().to_string();
                    doc.file_stem = sanitize_filename(&doc.name);
                }
            }
        } else {
            doc.id = Uuid::new_v4().to_string();
            doc.file_stem = sanitize_filename(&doc.name);
        }

        self.save(doc.clone())?;
        Ok(doc)
    }

    /// Checks whether a `Ctrl + Alt + <key>` macro shortcut collides with global bindings
    /// or another macro, or uses a forbidden trigger key.
    pub fn check_shortcut_collision(
        &self,
        key: &str,
        ignore_macro_name: Option<&str>,
        global_ctrl_alt_keys: &[&str],
    ) -> Result<(), InputError> {
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        if is_forbidden_macro_key(trimmed) {
            return Err(InputError::Macro(
                qp_core::macro_model::MacroError::ForbiddenShortcutKey(trimmed.to_string()),
            ));
        }
        let norm = normalize_binding_token(trimmed);
        if global_ctrl_alt_keys
            .iter()
            .any(|g| normalize_binding_token(g) == norm)
        {
            return Err(InputError::MacroShortcutCollision(trimmed.to_string()));
        }
        for m in &self.macros {
            if ignore_macro_name.is_some_and(|ig| m.name.eq_ignore_ascii_case(ig)) {
                continue;
            }
            if let Some(ref existing) = m.shortcut_key {
                if normalize_binding_token(existing) == norm {
                    return Err(InputError::MacroShortcutCollision(trimmed.to_string()));
                }
            }
        }
        Ok(())
    }

    fn script_path(&self, stem: &str) -> PathBuf {
        self.dir.join(format!("{stem}.json"))
    }
}

fn collect_dependencies(
    doc: &MacroScript,
    lookup: &HashMap<String, MacroScript>,
) -> Vec<MacroScript> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<String> = doc
        .segments
        .iter()
        .flat_map(|s| s.macro_names.iter().cloned())
        .collect();
    while let Some(name) = stack.pop() {
        let key = name.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        if let Some(src) = lookup.get(&key) {
            if src.kind == MacroKind::Composite {
                for seg in &src.segments {
                    stack.extend(seg.macro_names.iter().cloned());
                }
            }
            out.push(src.clone());
        }
    }
    out
}

/// Ensures `MacroSpeed` default helper stays re-exported for callers needing the 9 discrete options.
pub const fn speed_options() -> [MacroSpeed; 9] {
    MacroSpeed::ALL
}
