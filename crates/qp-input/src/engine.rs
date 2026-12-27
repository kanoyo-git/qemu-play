//! Clean-room Keymapper Runtime Engine implementing all 15 control primitives,
//! the 4-state input handling gate, safe bounded script interpreter, and JSON/TOML scheme store.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::f64::consts::FRAC_1_SQRT_2;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use qp_core::config::{load_json, load_toml, save_json, save_toml};
use qp_core::keymap::{
    default_profile_fallback, empty_passthrough_scheme_file, is_system_or_launcher_package,
    load_builtin_profile, ControlItem, ControlKind, ControlScheme, ControlSchemeFile,
    DirectionKeys, FreeLookInputMode, GamepadBindingMode, GamepadStick, MobaCastMode, Point2D,
    UnmappedKeyPolicy, MAX_BOOKMARKED_SCHEMES, MAX_SCRIPT_LOOP_DEPTH,
};
use qp_core::models::LocalizedText;
use qp_core::paths::AppPaths;
use serde::{Deserialize, Serialize};

use crate::qkey::{
    canonical_name_to_qnum, canonicalize_binding_token, is_host_meta_qnum,
    normalize_binding_token, normalize_binding_token_cow, parse_combo_tokens, token_matches,
};
use crate::sink::{GuestInputEvent, HostInputEvent, InputSink, TouchKind, ViewportGeometry};
use crate::touch_pool::{SlotOwner, TouchPool};
use crate::InputError;

const GRAVITY_MPS2: f64 = 9.80665;
const TICK_STEP_MS: u64 = 8;
const ZOOM_WHEEL_IDLE_MS: u64 = 120;
const AUTO_CAST_HOLD_MS: u64 = 24;
const MAX_SCRIPT_ITERATIONS: u32 = 1_000;
const MAX_SCRIPT_STEPS: u32 = 10_000;
const MAX_SCRIPT_DURATION: Duration = Duration::from_secs(30);
const SCRIPT_LOOP_MIN_WAIT: Duration = Duration::from_millis(1);
const MOUSE_ACCEL_MAX_MULT: f64 = 2.8;
const TILT_EPSILON: f32 = 1e-3;
const AIM_MAX_RAW_MAG: f64 = 4000.0;
const AIM_RECENTER_MIN_GAP_MS: u64 = 1;
const AIM_RECENTER_MAX_GAP_MS: u64 = 2;
const AIM_RECENTER_SETTLE_MS: u64 = 1;
/// Shared mouse-to-touch pan pacing interval (500 Hz): strictly exceeds 2x 240 Hz Nyquist while
/// halving QEMU 64-entry virtqueue and Android InputDispatcher load during multi-slot combat.
pub const PAN_STEP_INTERVAL_MS: u64 = 2;
/// Ultra-high-FPS mouse-to-touch pan pacing interval (1000 Hz) when guest target FPS > 240 Hz.
pub const ULTRA_HIGH_FPS_PAN_INTERVAL_MS: u64 = 1;

/// Returns the authoritative pan pacing interval for a guest target refresh rate.
pub const fn pan_interval_for_target_fps(target_fps: u32) -> Duration {
    if target_fps > 240 {
        Duration::from_millis(ULTRA_HIGH_FPS_PAN_INTERVAL_MS)
    } else {
        Duration::from_millis(PAN_STEP_INTERVAL_MS)
    }
}
const AIM_IDLE_RECENTER_MS: u64 = 220;
const AIM_IDLE_EDGE_THRESHOLD_PCT: f64 = 16.0;
const AIM_MIN_DRAIN_VEL_PCT_PER_MS: f64 = 0.08;
const AIM_MAX_DRAIN_VEL_PCT_PER_MS: f64 = 6.0;
const AIM_VEL_RESET_GAP_MS: f64 = 25.0;
const AIM_PENDING_CLAMP_PCT: f64 = 180.0;

/// Global 4-state input routing gate.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputGateState {
    #[default]
    NoFocus = 1,
    MappingActive = 2,
    TextImeAutoSuspend = 3,
    RawBypass = 4,
}

impl InputGateState {
    pub fn from_u8(val: u8) -> Self {
        match val {
            2 => Self::MappingActive,
            3 => Self::TextImeAutoSuspend,
            4 => Self::RawBypass,
            _ => Self::NoFocus,
        }
    }
}

/// Lightweight overlay badge descriptor sent to the GTK4 Cairo HUD.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayControlSnapshot {
    pub id: String,
    pub kind_tag: String,
    pub anchor_x: f32,
    pub anchor_y: f32,
    pub radius: Option<f32>,
    pub label_offset_x: f32,
    pub label_offset_y: f32,
    pub primary_key: String,
    pub secondary_key: Option<String>,
    pub visible: bool,
    pub active: bool,
    pub label: LocalizedText,
}

/// Full HUD overlay snapshot pushed only on meaningful state transitions.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OverlaySnapshot {
    pub package_id: String,
    pub scheme_id: String,
    pub scheme_name: String,
    pub gate_state: InputGateState,
    pub has_active_profile: bool,
    pub aim_locked: bool,
    pub aim_suspended: bool,
    pub overlay_opacity: f32,
    pub controls: Vec<OverlayControlSnapshot>,
}

/// Compact active-control HUD state published on every press/release without cloning strings.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OverlayActiveState {
    pub has_active_profile: bool,
    pub aim_locked: bool,
    pub aim_suspended: bool,
    pub active_mask_lo: u64,
    pub active_mask_hi: u64,
    /// Overflow active indices for schemes with more than 128 controls.
    pub active_extra: Vec<u16>,
}

impl OverlayActiveState {
    pub fn is_active(&self, idx: usize) -> bool {
        if idx < 64 {
            (self.active_mask_lo & (1u64 << idx)) != 0
        } else if idx < 128 {
            (self.active_mask_hi & (1u64 << (idx - 64))) != 0
        } else {
            u16::try_from(idx).is_ok_and(|i| self.active_extra.contains(&i))
        }
    }

    pub fn set_active(&mut self, idx: usize) {
        if idx < 64 {
            self.active_mask_lo |= 1u64 << idx;
        } else if idx < 128 {
            self.active_mask_hi |= 1u64 << (idx - 64);
        } else if let Ok(i) = u16::try_from(idx) {
            if !self.active_extra.contains(&i) {
                self.active_extra.push(i);
            }
        }
    }
}

/// Persists and resolves per-app control schemes (JSON primary, TOML supported).
#[derive(Debug, Clone)]
pub struct SchemeStore {
    keymaps_dir: PathBuf,
}

impl SchemeStore {
    pub fn from_paths(paths: &AppPaths) -> Self {
        Self::new(paths.keymaps_dir())
    }

    pub fn new(keymaps_dir: PathBuf) -> Self {
        Self { keymaps_dir }
    }

    pub fn package_dir(&self, package_id: &str) -> PathBuf {
        self.keymaps_dir
            .join(qp_core::paths::sanitize_filename(package_id))
    }

    /// Returns `true` when `package_id` has an explicit user override or built-in control scheme.
    pub fn has_dedicated_scheme(&self, package_id: &str) -> bool {
        if is_system_or_launcher_package(package_id) {
            return false;
        }
        let dir = self.package_dir(package_id);
        dir.join("schemes.json").is_file()
            || dir.join("schemes.toml").is_file()
            || load_builtin_profile(package_id).is_some()
    }

    /// Loads a dedicated scheme for `package_id`, returning `None` for launchers/system apps
    /// and unmapped apps so game controls stay hidden and passthrough until configured.
    pub fn load_app_scheme_optional(
        &self,
        package_id: &str,
    ) -> Result<Option<ControlSchemeFile>, InputError> {
        if is_system_or_launcher_package(package_id) {
            return Ok(None);
        }
        let dir = self.package_dir(package_id);
        let json_path = dir.join("schemes.json");
        if json_path.is_file() {
            let mut file: ControlSchemeFile = load_json(&json_path)?;
            file.validate()?;
            normalize_scheme_file_bindings(&mut file);
            upgrade_standoff2_shop_script(&mut file);
            return Ok(Some(file));
        }
        let toml_path = dir.join("schemes.toml");
        if toml_path.is_file() {
            let mut file: ControlSchemeFile = load_toml(&toml_path)?;
            file.validate()?;
            normalize_scheme_file_bindings(&mut file);
            upgrade_standoff2_shop_script(&mut file);
            return Ok(Some(file));
        }
        if let Some(res) = load_builtin_profile(package_id) {
            return Ok(Some(res?));
        }
        Ok(None)
    }

    /// Loads user override (`schemes.json` or `schemes.toml`), else builtin profile, else fallback.
    pub fn load_scheme_for_app(&self, package_id: &str) -> Result<ControlSchemeFile, InputError> {
        if let Some(file) = self.load_app_scheme_optional(package_id)? {
            return Ok(file);
        }
        Ok(default_profile_fallback(package_id))
    }

    pub fn save_user_scheme(&self, file: &ControlSchemeFile) -> Result<PathBuf, InputError> {
        file.validate()?;
        let path = self.package_dir(&file.package_id).join("schemes.json");
        save_json(&path, file)?;
        Ok(path)
    }

    pub fn save_user_scheme_toml(&self, file: &ControlSchemeFile) -> Result<PathBuf, InputError> {
        file.validate()?;
        let path = self.package_dir(&file.package_id).join("schemes.toml");
        save_toml(&path, file)?;
        Ok(path)
    }

    pub fn export_scheme(&self, file: &ControlSchemeFile, dest: &Path) -> Result<(), InputError> {
        file.validate()?;
        if dest.extension().and_then(|e| e.to_str()) == Some("toml") {
            save_toml(dest, file)?;
        } else {
            save_json(dest, file)?;
        }
        Ok(())
    }

    pub fn import_scheme(&self, src: &Path) -> Result<ControlSchemeFile, InputError> {
        let mut file: ControlSchemeFile = if src.extension().and_then(|e| e.to_str()) == Some("toml")
        {
            load_toml(src)?
        } else {
            load_json(src)?
        };
        file.validate()?;
        normalize_scheme_file_bindings(&mut file);
        Ok(file)
    }

    pub fn reset_scheme(&self, package_id: &str) -> Result<ControlSchemeFile, InputError> {
        let dir = self.package_dir(package_id);
        for name in ["schemes.json", "schemes.toml"] {
            let p = dir.join(name);
            if p.exists() {
                fs::remove_file(&p).map_err(|source| InputError::Io { path: p, source })?;
            }
        }
        if let Some(res) = load_builtin_profile(package_id) {
            return Ok(res?);
        }
        Ok(default_profile_fallback(package_id))
    }
}

fn canonicalize_key_vec(keys: &mut [String]) {
    for key in keys.iter_mut() {
        let canon = canonicalize_binding_token(key);
        if !canon.is_empty() {
            *key = canon;
        }
    }
}

fn canonicalize_direction_keys(dir: &mut DirectionKeys) {
    canonicalize_key_vec(&mut dir.up);
    canonicalize_key_vec(&mut dir.left);
    canonicalize_key_vec(&mut dir.down);
    canonicalize_key_vec(&mut dir.right);
}

const STANDOFF2_BUY_CLOSE_CMD: &str = "toggleCursor 88 0 100 16";
const SCRIPT_CLICK_RESUME_DELAY_MS: u64 = 40;

/// Upgrades legacy Standoff 2 `buy_menu` tap bindings and v1 `toggleCursor` scripts in place
/// so existing user schemes automatically show the cursor on shop open and restore F1 aim lock
/// on shop close (via hotkey or clicking the top-right close button), while keeping customized
/// anchor coordinates, keys, and edited scripts intact.
pub fn upgrade_standoff2_shop_script(file: &mut ControlSchemeFile) {
    if file.package_id != "com.axlebolt.standoff2" {
        return;
    }
    for scheme in &mut file.schemes {
        for item in &mut scheme.controls {
            if item.id == "buy_menu" {
                match &mut item.kind {
                    ControlKind::Tap { anchor, keys } => {
                        item.kind = ControlKind::Script {
                            anchor: *anchor,
                            keys: keys.clone(),
                            on_press: vec![
                                "tap anchor 20".to_string(),
                                STANDOFF2_BUY_CLOSE_CMD.to_string(),
                            ],
                            on_release: Vec::new(),
                        };
                    }
                    ControlKind::Script {
                        on_press,
                        on_release,
                        ..
                    } if on_release.is_empty()
                        && on_press.len() == 2
                        && on_press[0] == "tap anchor 20"
                        && on_press[1] == "toggleCursor" =>
                    {
                        on_press[1] = STANDOFF2_BUY_CLOSE_CMD.to_string();
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Canonicalizes persisted binding tokens (including legacy `Cyrillic_*` names) to
/// layout-independent US-QWERTY tokens across every scheme and control in `file`.
pub fn normalize_scheme_file_bindings(file: &mut ControlSchemeFile) {
    for scheme in &mut file.schemes {
        for item in &mut scheme.controls {
            match &mut item.kind {
                ControlKind::Tap { keys, .. }
                | ControlKind::RepeatedTap { keys, .. }
                | ControlKind::Swipe { keys, .. }
                | ControlKind::Script { keys, .. } => canonicalize_key_vec(keys),
                ControlKind::DPad {
                    keys,
                    speed_modifiers,
                    ..
                } => {
                    canonicalize_direction_keys(keys);
                    for sm in speed_modifiers {
                        canonicalize_key_vec(&mut sm.keys);
                    }
                }
                ControlKind::AimPanShoot {
                    toggle_keys,
                    suspend_keys,
                    fire,
                    free_look,
                    ads_modifier,
                    ..
                } => {
                    canonicalize_key_vec(toggle_keys);
                    canonicalize_key_vec(suspend_keys);
                    if let Some(f) = fire {
                        canonicalize_key_vec(&mut f.keys);
                    }
                    if let Some(fl) = free_look {
                        canonicalize_key_vec(&mut fl.keys);
                    }
                    if let Some(ads) = ads_modifier {
                        canonicalize_key_vec(&mut ads.keys);
                    }
                }
                ControlKind::FreeLook {
                    hold_keys, keys, ..
                } => {
                    canonicalize_key_vec(hold_keys);
                    canonicalize_direction_keys(keys);
                }
                ControlKind::Zoom {
                    keys_in,
                    keys_out,
                    wheel_modifier,
                    ..
                } => {
                    canonicalize_key_vec(keys_in);
                    canonicalize_key_vec(keys_out);
                    canonicalize_key_vec(wheel_modifier);
                }
                ControlKind::MobaDPad { move_keys, .. } => canonicalize_key_vec(move_keys),
                ControlKind::MobaSkillPad {
                    keys,
                    autocast_toggle_keys,
                    cancel,
                    ..
                } => {
                    canonicalize_key_vec(keys);
                    canonicalize_key_vec(autocast_toggle_keys);
                    if let Some(cn) = cancel {
                        canonicalize_key_vec(&mut cn.keys);
                    }
                }
                ControlKind::Rotate {
                    keys_cw, keys_ccw, ..
                } => {
                    canonicalize_key_vec(keys_cw);
                    canonicalize_key_vec(keys_ccw);
                }
                ControlKind::Tilt { keys, .. } => canonicalize_direction_keys(keys),
                ControlKind::EdgeScroll { .. }
                | ControlKind::Scroll { .. }
                | ControlKind::GamepadBinding { .. } => {}
            }
        }
    }
}

#[derive(Debug, Clone)]
struct ComboBinding {
    parts: Vec<String>,
}

impl ComboBinding {
    fn from_raw(raw: &str) -> Option<Self> {
        let parts = parse_combo_tokens(raw);
        if parts.is_empty() {
            None
        } else {
            Some(Self { parts })
        }
    }

    fn matches_press(&self, pressed_token: &str, held: &HashSet<Cow<'static, str>>) -> bool {
        if !self.parts.iter().any(|p| token_matches(p, pressed_token)) {
            return false;
        }
        self.parts
            .iter()
            .all(|p| held.iter().any(|h| token_matches(p, h)))
    }

    fn involves(&self, token: &str) -> bool {
        self.parts.iter().any(|p| token_matches(p, token))
    }
}

fn compile_bindings(raw: &[String]) -> Vec<ComboBinding> {
    raw.iter()
        .filter_map(|s| ComboBinding::from_raw(s))
        .collect()
}

fn any_matches_press(
    bindings: &[ComboBinding],
    token: &str,
    held: &HashSet<Cow<'static, str>>,
) -> bool {
    bindings.iter().any(|b| b.matches_press(token, held))
}

fn any_held(bindings: &[ComboBinding], held: &HashSet<Cow<'static, str>>) -> bool {
    bindings
        .iter()
        .any(|b| b.parts.iter().all(|p| held.iter().any(|h| token_matches(p, h))))
}

fn any_involves(bindings: &[ComboBinding], token: &str) -> bool {
    bindings.iter().any(|b| b.involves(token))
}

fn compile_dir_bindings(keys: &DirectionKeys) -> [Vec<ComboBinding>; 4] {
    [
        compile_bindings(&keys.up),
        compile_bindings(&keys.left),
        compile_bindings(&keys.down),
        compile_bindings(&keys.right),
    ]
}

// Runtime control state structs

#[derive(Debug, Clone)]
struct RepeatState {
    active: bool,
    key_held: bool,
    finger_down: bool,
    completed: u32,
    next_at: Instant,
}

#[derive(Debug, Clone)]
struct DPadState {
    dir_held: [bool; 4],
    mod_held: Vec<bool>,
    analog_vec: (f64, f64),
    touch_active: bool,
    cur_x: f64,
    cur_y: f64,
    activated_at: Option<Instant>,
    last_input_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    moving: bool,
}

#[derive(Debug, Clone)]
struct AimState {
    locked: bool,
    suspended: bool,
    ads_active: bool,
    free_look_active: bool,
    fire_active: bool,
    pan_down: bool,
    last_pan_slot: Option<usize>,
    cur_x: f64,
    cur_y: f64,
    recenter_at: Option<Instant>,
    pan_settle_until: Option<Instant>,
    pending_dx: f64,
    pending_dy: f64,
    pending_from_recenter: bool,
    recenter_dir: (i8, i8),
    ema_vel_pct_per_ms: f64,
    last_pan_emit_at: Option<Instant>,
    last_move_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    stick_vec: (f32, f32),
}

#[derive(Debug, Clone)]
struct FreeLookState {
    active: bool,
    last_pan_slot: Option<usize>,
    dir_held: [bool; 4],
    cur_x: f64,
    cur_y: f64,
    recenter_at: Option<Instant>,
    last_move_at: Option<Instant>,
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct SwipeState {
    active: bool,
    key_held: bool,
    started_at: Instant,
    last_tick_at: Option<Instant>,
    duration_ms: f64,
    holding_end: bool,
    cur_x: f64,
    cur_y: f64,
}

#[derive(Debug, Clone)]
struct ZoomState {
    active: bool,
    in_held: bool,
    out_held: bool,
    progress: f64,
    direction: f64,
    idle_release_at: Option<Instant>,
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct MobaDPadState {
    active: bool,
    key_held: bool,
    cur_x: f64,
    cur_y: f64,
    target_dx: f64,
    target_dy: f64,
    expire_at: Option<Instant>,
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SkillPhase {
    Idle,
    Aiming,
    PreviewHold,
    AutoCasting,
    Canceling,
}

#[derive(Debug, Clone)]
struct MobaSkillState {
    phase: SkillPhase,
    effective_mode: MobaCastMode,
    started_at: Option<Instant>,
    phase_at: Option<Instant>,
    last_tick_at: Option<Instant>,
    cur_x: f64,
    cur_y: f64,
    cancel_start_x: f64,
    cancel_start_y: f64,
}

#[derive(Debug, Clone)]
struct RotateState {
    active: bool,
    cw_held: bool,
    ccw_held: bool,
    angle_deg: f64,
    activated_at: Option<Instant>,
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct EdgeScrollState {
    active: bool,
    hover_started_at: Option<Instant>,
    recenter_at: Option<Instant>,
    cur_x: f64,
    cur_y: f64,
    dir_x: f64,
    dir_y: f64,
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct ScrollGestureState {
    active: bool,
    started_at: Instant,
    last_tick_at: Option<Instant>,
    duration_ms: f64,
    start_x: f64,
    start_y: f64,
    end_x: f64,
    end_y: f64,
}

#[derive(Debug, Clone)]
struct TiltState {
    dir_held: [bool; 4],
    roll_deg: f64,
    pitch_deg: f64,
    last_emitted: (f32, f32, f32),
    last_tick_at: Option<Instant>,
}

#[derive(Debug, Clone)]
enum DTouchExpr {
    Const(f64),
    RelX(f64),
    RelY(f64),
}

impl DTouchExpr {
    fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim().to_ascii_lowercase();
        if let Ok(v) = s.parse::<f64>() {
            return if v.is_finite() {
                Ok(Self::Const(v))
            } else {
                Err("non-finite dtouch coordinate".to_string())
            };
        }
        if let Some(rest) = s.strip_prefix('x') {
            let offset = if rest.is_empty() {
                0.0
            } else {
                rest.parse::<f64>()
                    .map_err(|_| format!("invalid dtouch expression '{raw}'"))?
            };
            return Ok(Self::RelX(offset));
        }
        if let Some(rest) = s.strip_prefix('y') {
            let offset = if rest.is_empty() {
                0.0
            } else {
                rest.parse::<f64>()
                    .map_err(|_| format!("invalid dtouch expression '{raw}'"))?
            };
            return Ok(Self::RelY(offset));
        }
        Err(format!("unsupported dtouch expression '{raw}'"))
    }

    fn eval(&self, cursor: (f64, f64)) -> f64 {
        match *self {
            Self::Const(v) => v,
            Self::RelX(off) => cursor.0 + off,
            Self::RelY(off) => cursor.1 + off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum ScriptAimAction {
    Enter,
    Exit,
    Toggle,
    ToggleSuspend {
        resume_rect: Option<(f64, f64, f64, f64)>,
    },
}

#[derive(Debug, Clone)]
enum ScriptOp {
    Wait(u64),
    Tap { points: Vec<(f64, f64)>, hold_ms: u64 },
    TapAnchor { hold_ms: u64 },
    Swipe { points: Vec<(f64, f64)>, duration_ms: u64 },
    TouchDown { slot: u8, x: f64, y: f64 },
    TouchMove { slot: u8, x: f64, y: f64 },
    TouchUp { slot: u8 },
    DTouch([DTouchExpr; 4]),
    MouseDown { x: f64, y: f64 },
    MouseUp { x: f64, y: f64 },
    MouseMove { x: f64, y: f64 },
    MouseWheel(i32),
    KeyDown(u32),
    KeyUp(u32),
    Text(String),
    Loop { count: Option<u32>, body: Vec<ScriptOp> },
    Abort,
    EnterShoot,
    ExitShoot,
    ToggleShoot,
    ToggleCursor {
        resume_rect: Option<(f64, f64, f64, f64)>,
    },
}

#[derive(Debug, Clone)]
struct ScriptFrame {
    ops: Vec<ScriptOp>,
    ip: usize,
    remaining_loops: Option<u32>,
    is_loop: bool,
    iter_started_at: Instant,
}

#[derive(Debug, Clone)]
struct ScriptSwipeState {
    points: Vec<(f64, f64)>,
    started_at: Instant,
    last_tick_at: Option<Instant>,
    duration_ms: f64,
    slot: u8,
}

#[derive(Debug, Clone)]
struct ActiveScript {
    stack: Vec<ScriptFrame>,
    resume_at: Option<Instant>,
    pending_tap_release: Option<(Vec<u8>, Instant)>,
    active_swipe: Option<ScriptSwipeState>,
    held_slots: HashSet<u8>,
    held_keys: HashSet<u32>,
    started_at: Instant,
    iterations_executed: u32,
    steps_executed: u32,
}

#[derive(Debug, Clone)]
struct ScriptState {
    anchor: Point2D,
    on_press_ops: Vec<ScriptOp>,
    on_release_ops: Vec<ScriptOp>,
    running: Option<ActiveScript>,
}

enum RuntimeControl {
    Tap {
        anchor: Point2D,
        bindings: Vec<ComboBinding>,
        active: bool,
    },
    RepeatedTap {
        anchor: Point2D,
        bindings: Vec<ComboBinding>,
        count: u32,
        delay_ms: u32,
        repeat_until_release: bool,
        state: RepeatState,
    },
    DPad {
        center: Point2D,
        radius: f32,
        speed: f32,
        activation_delay_ms: u32,
        activation_speed: f32,
        deadzone_radius: f32,
        expiry_time_ms: Option<u32>,
        dir_bindings: [Vec<ComboBinding>; 4],
        gamepad_stick: Option<GamepadStick>,
        speed_modifiers: Vec<(Vec<ComboBinding>, f32)>,
        state: DPadState,
    },
    AimPanShoot {
        anchor: Point2D,
        toggle_bindings: Vec<ComboBinding>,
        suspend_bindings: Vec<ComboBinding>,
        sensitivity_x: f32,
        sensitivity_ratio_y: f32,
        mouse_acceleration: bool,
        edge_margin_pct: f32,
        recenter_delay_ms: u32,
        fire_anchor: Option<Point2D>,
        fire_bindings: Vec<ComboBinding>,
        free_look_anchor: Option<Point2D>,
        free_look_bindings: Vec<ComboBinding>,
        ads_bindings: Vec<ComboBinding>,
        ads_multiplier: f32,
        ads_hold_mode: bool,
        gamepad_stick: Option<GamepadStick>,
        gamepad_sensitivity: f32,
        state: AimState,
    },
    FreeLook {
        anchor: Point2D,
        input_mode: FreeLookInputMode,
        hold_bindings: Vec<ComboBinding>,
        dir_bindings: [Vec<ComboBinding>; 4],
        sensitivity: f32,
        speed: f32,
        mouse_acceleration: bool,
        edge_reset_ms: u32,
        state: FreeLookState,
    },
    Swipe {
        start: Point2D,
        end: Point2D,
        speed: f32,
        hold: bool,
        cancel_on_release: bool,
        bindings: Vec<ComboBinding>,
        state: SwipeState,
    },
    Zoom {
        center: Point2D,
        spread_a: Point2D,
        spread_b: Point2D,
        in_bindings: Vec<ComboBinding>,
        out_bindings: Vec<ComboBinding>,
        wheel_modifier: Vec<ComboBinding>,
        speed: f32,
        amplitude: f32,
        acceleration: f32,
        consume_wheel: bool,
        state: ZoomState,
    },
    MobaDPad {
        center: Point2D,
        radius: f32,
        hero_origin: Point2D,
        move_bindings: Vec<ComboBinding>,
        dpad_speed: f32,
        hero_speed: f32,
        state: MobaDPadState,
    },
    MobaSkillPad {
        anchor: Point2D,
        hero_origin: Point2D,
        radius: f32,
        deadzone_radius: f32,
        y_axis_ratio: f32,
        cast_mode: MobaCastMode,
        bindings: Vec<ComboBinding>,
        autocast_toggle_bindings: Vec<ComboBinding>,
        stop_movement_on_cast: bool,
        min_skill_time_ms: u32,
        min_skill_hold_time_ms: u32,
        min_swipe_radius: f32,
        cancel_enabled: bool,
        cancel_anchor: Option<Point2D>,
        cancel_bindings: Vec<ComboBinding>,
        cancel_speed: f32,
        no_cancel_on_switch: bool,
        cancel_grace_ms: u32,
        state: MobaSkillState,
    },
    Rotate {
        center: Point2D,
        radius: f32,
        starting_angle_deg: f32,
        cw_bindings: Vec<ComboBinding>,
        ccw_bindings: Vec<ComboBinding>,
        speed: f32,
        activation_delay_ms: u32,
        state: RotateState,
    },
    EdgeScroll {
        center: Point2D,
        enabled: bool,
        velocity_x: f32,
        velocity_y: f32,
        margin_x_pct: f32,
        margin_y_pct: f32,
        reset_delay_ms: u32,
        speed_up_factor: f32,
        speed_up_wait_ms: u32,
        state: EdgeScrollState,
    },
    Scroll {
        anchor: Point2D,
        speed: f32,
        amplitude: f32,
        consume_wheel: bool,
        state: ScrollGestureState,
    },
    Tilt {
        dir_bindings: [Vec<ComboBinding>; 4],
        max_angle_deg: f32,
        speed: f32,
        auto_reset: bool,
        state: TiltState,
    },
    Script {
        bindings: Vec<ComboBinding>,
        state: ScriptState,
    },
    GamepadBinding {
        anchor: Point2D,
        token: String,
        controller_slot: u8,
        mode: GamepadBindingMode,
        radius: f32,
        axis_sensitivity: f32,
        active: bool,
    },
}

struct ControlMeta {
    item: ControlItem,
    exclusive_enabled: bool,
    exclusive_delay_ms: u32,
    runtime: RuntimeControl,
}

/// Complete low-latency keymapper runtime engine driving a `TouchPool` and `InputSink`.
pub struct KeymapperEngine {
    scheme_file: ControlSchemeFile,
    scheme_store: Option<SchemeStore>,
    viewport: ViewportGeometry,
    pool: TouchPool,
    gate: InputGateState,
    focused: bool,
    ime_active: bool,
    bypass: bool,
    has_active_profile: bool,
    overlay_opacity: f32,
    pressed_tokens: HashSet<Cow<'static, str>>,
    forwarded_qcodes: HashSet<u32>,
    forwarded_qcode_by_phys: HashMap<u32, u32>,
    text_consumed_keys: HashSet<u32>,
    last_cursor_norm: (f64, f64),
    direct_pointer_down: bool,
    direct_pointer_down_norm: Option<(f64, f64)>,
    direct_pointer_last_emit_at: Option<Instant>,
    direct_pointer_pending_norm: Option<(f64, f64)>,
    exclusive_until: Option<Instant>,
    script_aim_suspended: bool,
    script_aim_resume_rect: Option<(f64, f64, f64, f64)>,
    script_aim_resume_at: Option<Instant>,
    controls: Vec<ControlMeta>,
    aim_locked_cached: bool,
    aim_suspended_cached: bool,
    pan_step_interval: Duration,
    overlay_dirty: bool,
    overlay_layout_dirty: bool,
}

impl KeymapperEngine {
    pub fn new(scheme_file: ControlSchemeFile, viewport: ViewportGeometry, max_slots: usize) -> Self {
        let opacity = scheme_file
            .active_scheme()
            .map(|s| s.overlay_opacity)
            .unwrap_or(0.65);
        let has_active_profile = scheme_file
            .active_scheme()
            .is_some_and(|s| !s.controls.is_empty());
        let mut engine = Self {
            scheme_file,
            scheme_store: None,
            viewport,
            pool: TouchPool::new(max_slots),
            gate: InputGateState::NoFocus,
            focused: false,
            ime_active: false,
            bypass: false,
            has_active_profile,
            overlay_opacity: opacity,
            pressed_tokens: HashSet::new(),
            forwarded_qcodes: HashSet::new(),
            forwarded_qcode_by_phys: HashMap::new(),
            text_consumed_keys: HashSet::new(),
            last_cursor_norm: (50.0, 50.0),
            direct_pointer_down: false,
            direct_pointer_down_norm: None,
            direct_pointer_last_emit_at: None,
            direct_pointer_pending_norm: None,
            exclusive_until: None,
            script_aim_suspended: false,
            script_aim_resume_rect: None,
            script_aim_resume_at: None,
            controls: Vec::new(),
            aim_locked_cached: false,
            aim_suspended_cached: false,
            pan_step_interval: Duration::from_millis(PAN_STEP_INTERVAL_MS),
            overlay_dirty: true,
            overlay_layout_dirty: true,
        };
        engine.rebuild_runtime_controls();
        engine
    }

    pub fn with_store(mut self, store: SchemeStore) -> Self {
        self.scheme_store = Some(store);
        self
    }

    pub fn with_subpixel_touch(mut self, enabled: bool) -> Self {
        self.pool.set_subpixel(enabled);
        self
    }

    pub fn with_target_fps(mut self, target_fps: u32) -> Self {
        self.set_target_fps(target_fps);
        self
    }

    pub fn set_target_fps(&mut self, target_fps: u32) {
        self.pan_step_interval = pan_interval_for_target_fps(target_fps);
    }

    pub fn pan_step_interval(&self) -> Duration {
        self.pan_step_interval
    }

    pub fn gate_state(&self) -> InputGateState {
        self.gate
    }

    pub fn viewport(&self) -> ViewportGeometry {
        self.viewport
    }

    pub fn touch_pool_mut(&mut self) -> &mut TouchPool {
        &mut self.pool
    }

    pub fn active_package(&self) -> &str {
        &self.scheme_file.package_id
    }

    pub fn scheme_file(&self) -> &ControlSchemeFile {
        &self.scheme_file
    }

    pub fn set_overlay_opacity(&mut self, opacity: f32) {
        self.overlay_opacity = opacity.clamp(0.0, 1.0);
        self.overlay_dirty = true;
        self.overlay_layout_dirty = true;
    }

    pub fn take_overlay_dirty(&mut self) -> bool {
        let d = self.overlay_dirty || self.overlay_layout_dirty;
        self.overlay_dirty = false;
        d
    }

    pub fn take_overlay_layout_dirty(&mut self) -> bool {
        let d = self.overlay_layout_dirty;
        self.overlay_layout_dirty = false;
        d
    }

    fn refresh_aim_lock_cache(&mut self) {
        let mut locked = false;
        let mut suspended = false;
        for c in &self.controls {
            if let RuntimeControl::AimPanShoot { state, .. } = &c.runtime {
                if state.locked {
                    if state.suspended {
                        suspended = true;
                    } else {
                        locked = true;
                    }
                }
            }
        }
        self.aim_locked_cached = self.gate == InputGateState::MappingActive && locked;
        self.aim_suspended_cached = suspended;
    }

    pub fn is_pointer_locked(&self) -> bool {
        self.aim_locked_cached
    }

    pub fn is_aim_suspended(&self) -> bool {
        self.aim_suspended_cached
    }

    /// Computes compact active-control flags without cloning any control strings.
    pub fn overlay_active_state(&self) -> OverlayActiveState {
        let mut out = OverlayActiveState {
            has_active_profile: self.has_active_profile,
            aim_locked: self.aim_locked_cached,
            aim_suspended: self.aim_suspended_cached,
            active_mask_lo: 0,
            active_mask_hi: 0,
            active_extra: Vec::new(),
        };
        for (idx, meta) in self.controls.iter().enumerate() {
            let (_, _, active, _) = control_overlay_info(&meta.runtime);
            if active {
                out.set_active(idx);
            }
        }
        out
    }

    pub fn bookmarked_schemes(&self) -> Vec<&ControlScheme> {
        self.scheme_file
            .schemes
            .iter()
            .filter(|s| s.bookmarked)
            .take(MAX_BOOKMARKED_SCHEMES)
            .collect()
    }

    pub fn set_scheme_bookmarked(
        &mut self,
        scheme_id: &str,
        bookmarked: bool,
    ) -> Result<(), InputError> {
        if bookmarked {
            let count = self
                .scheme_file
                .schemes
                .iter()
                .filter(|s| s.id != scheme_id && s.bookmarked)
                .count();
            if count >= MAX_BOOKMARKED_SCHEMES {
                return Err(InputError::TooManyBookmarks {
                    max: MAX_BOOKMARKED_SCHEMES,
                });
            }
        }
        let scheme = self
            .scheme_file
            .schemes
            .iter_mut()
            .find(|s| s.id == scheme_id)
            .ok_or_else(|| InputError::SchemeNotFound(scheme_id.to_string()))?;
        scheme.bookmarked = bookmarked;
        self.overlay_dirty = true;
        self.overlay_layout_dirty = true;
        Ok(())
    }

    pub fn replace_scheme_file(
        &mut self,
        file: ControlSchemeFile,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        file.validate()?;
        self.release_all_mapped(sink)?;
        self.overlay_opacity = file
            .active_scheme()
            .map(|s| s.overlay_opacity)
            .unwrap_or(self.overlay_opacity);
        self.scheme_file = file;
        self.has_active_profile = self
            .scheme_file
            .active_scheme()
            .is_some_and(|s| !s.controls.is_empty());
        self.rebuild_runtime_controls();
        self.recompute_gate(sink)?;
        self.overlay_dirty = true;
        self.overlay_layout_dirty = true;
        Ok(())
    }

    pub fn switch_scheme(
        &mut self,
        scheme_id: &str,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        if !self.scheme_file.schemes.iter().any(|s| s.id == scheme_id) {
            return Err(InputError::SchemeNotFound(scheme_id.to_string()));
        }
        self.release_all_mapped(sink)?;
        self.scheme_file.active_scheme_id = scheme_id.to_string();
        if let Some(s) = self.scheme_file.active_scheme() {
            self.overlay_opacity = s.overlay_opacity;
        }
        self.has_active_profile = self
            .scheme_file
            .active_scheme()
            .is_some_and(|s| !s.controls.is_empty());
        self.rebuild_runtime_controls();
        self.recompute_gate(sink)?;
        self.overlay_dirty = true;
        self.overlay_layout_dirty = true;
        Ok(())
    }

    pub fn load_app_scheme(
        &mut self,
        package: &str,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let next = if let Some(store) = &self.scheme_store {
            store
                .load_app_scheme_optional(package)?
                .unwrap_or_else(|| empty_passthrough_scheme_file(package))
        } else if !is_system_or_launcher_package(package) {
            if let Some(res) = load_builtin_profile(package) {
                res?
            } else {
                empty_passthrough_scheme_file(package)
            }
        } else {
            empty_passthrough_scheme_file(package)
        };
        self.replace_scheme_file(next, sink)
    }

    pub fn overlay_snapshot(&self) -> OverlaySnapshot {
        let active_scheme = self.scheme_file.active_scheme();
        let controls = self
            .controls
            .iter()
            .map(|meta| {
                let (anchor, radius, active, kind_tag) = control_overlay_info(&meta.runtime);
                let bound = meta.item.bound_keys();
                OverlayControlSnapshot {
                    id: meta.item.id.clone(),
                    kind_tag: kind_tag.to_string(),
                    anchor_x: anchor.x,
                    anchor_y: anchor.y,
                    radius,
                    label_offset_x: meta.item.overlay.offset_x,
                    label_offset_y: meta.item.overlay.offset_y,
                    primary_key: bound.first().cloned().unwrap_or_default(),
                    secondary_key: bound.get(1).cloned(),
                    visible: meta.item.overlay.visible,
                    active,
                    label: meta.item.label.clone(),
                }
            })
            .collect();
        OverlaySnapshot {
            package_id: self.scheme_file.package_id.clone(),
            scheme_id: self.scheme_file.active_scheme_id.clone(),
            scheme_name: active_scheme.map(|s| s.name.clone()).unwrap_or_default(),
            gate_state: self.gate,
            has_active_profile: self.has_active_profile,
            aim_locked: self.is_pointer_locked(),
            aim_suspended: self.is_aim_suspended(),
            overlay_opacity: self.overlay_opacity,
            controls,
        }
    }

    /// Processes a host input event with zero heap allocations on the steady-state hot path.
    pub fn handle_event(
        &mut self,
        event: HostInputEvent,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        match event {
            HostInputEvent::FocusChanged(focused) => {
                self.focused = focused;
                self.recompute_gate(sink)?;
            }
            HostInputEvent::ImeActive(active) => {
                self.ime_active = active;
                if !active {
                    self.text_consumed_keys.clear();
                }
                self.recompute_gate(sink)?;
            }
            HostInputEvent::SetBypass(bypass) => {
                self.bypass = bypass;
                self.recompute_gate(sink)?;
            }
            HostInputEvent::UpdateViewport(vp) => {
                self.viewport = vp;
            }
            HostInputEvent::SwitchScheme(scheme_id) => {
                if let Err(err) = self.switch_scheme(&scheme_id, sink) {
                    tracing::warn!(scheme = %scheme_id, ?err, "failed to switch control scheme");
                }
            }
            HostInputEvent::LoadAppScheme { package } => {
                if let Err(err) = self.load_app_scheme(&package, sink) {
                    tracing::warn!(package = %package, ?err, "failed to load app scheme");
                }
            }
            HostInputEvent::ToggleAimLock => {
                if self.gate == InputGateState::MappingActive {
                    self.toggle_aim_lock(now, sink)?;
                }
            }
            HostInputEvent::Text(payload) => {
                if self.gate != InputGateState::NoFocus {
                    sink.send(GuestInputEvent::Text(payload))?;
                }
            }
            HostInputEvent::NavBack => sink.send(GuestInputEvent::NavBack)?,
            HostInputEvent::NavHome => sink.send(GuestInputEvent::NavHome)?,
            HostInputEvent::NavRecent => sink.send(GuestInputEvent::NavRecent)?,
            HostInputEvent::KeyDown { key, qcode } => {
                self.handle_key_down(&key, qcode, None, None, now, sink)?;
            }
            HostInputEvent::KeyUp { key, qcode } => {
                self.handle_key_up(&key, qcode, None, now, sink)?;
            }
            HostInputEvent::KeyDownCow { key, qcode } => {
                self.handle_key_down(&key, qcode, None, None, now, sink)?;
            }
            HostInputEvent::KeyUpCow { key, qcode } => {
                self.handle_key_up(&key, qcode, None, now, sink)?;
            }
            HostInputEvent::KeyDownLocalized {
                key,
                qcode,
                layout_qcode,
                text,
            } => {
                self.handle_key_down(&key, qcode, layout_qcode, text, now, sink)?;
            }
            HostInputEvent::KeyUpLocalized {
                key,
                qcode,
                layout_qcode,
            } => {
                self.handle_key_up(&key, qcode, layout_qcode, now, sink)?;
            }
            HostInputEvent::MouseButton { button, down, x, y } => {
                let norm = self.viewport.surface_to_norm_clamped(x, y);
                self.last_cursor_norm = norm;
                let token = button.binding_token();
                if self.gate == InputGateState::NoFocus {
                    return Ok(());
                }
                if self.gate == InputGateState::MappingActive {
                    if button == crate::sink::HostMouseButton::Left && !down {
                        // Confirm any Manual MOBA skill preview on left-click release.
                        self.confirm_manual_moba_skills(sink)?;
                    }
                    let consumed = if down {
                        self.pressed_tokens.insert(Cow::Borrowed(token));
                        self.dispatch_token_down(token, now, sink)?
                    } else {
                        self.pressed_tokens.remove(token);
                        self.dispatch_token_up(token, now, sink)?
                    };
                    if consumed {
                        return Ok(());
                    }
                    if self.is_pointer_locked() {
                        return Ok(());
                    }
                }
                // Direct touch fallback (single pointer slot) when unbound or in RAW/TEXT mode.
                if button == crate::sink::HostMouseButton::Left {
                    let (gx, gy) = self.viewport.norm_to_guest_px(norm.0, norm.1);
                    if down {
                        self.direct_pointer_down = true;
                        self.direct_pointer_down_norm = Some(norm);
                        self.direct_pointer_last_emit_at = Some(now);
                        self.direct_pointer_pending_norm = None;
                        self.pool
                            .begin(SlotOwner::DirectPointer, gx, gy, sink)?;
                    } else {
                        self.direct_pointer_down = false;
                        self.direct_pointer_last_emit_at = None;
                        self.direct_pointer_pending_norm = None;
                        let press_norm = self.direct_pointer_down_norm.take();
                        self.pool.end_at(&SlotOwner::DirectPointer, gx, gy, sink)?;
                        // Let the guest receive the close-button tap before re-locking aim so
                        // the menu canvas finishes dismissing before AimPan touches down.
                        if self.gate == InputGateState::MappingActive && self.script_aim_suspended {
                            if let Some((x1, y1, x2, y2)) = self.script_aim_resume_rect {
                                let in_rect = |p: (f64, f64)| {
                                    p.0 >= x1 && p.0 <= x2 && p.1 >= y1 && p.1 <= y2
                                };
                                if press_norm.is_none_or(in_rect) && in_rect(norm) {
                                    self.script_aim_suspended = false;
                                    self.script_aim_resume_rect = None;
                                    self.script_aim_resume_at = Some(
                                        now + Duration::from_millis(SCRIPT_CLICK_RESUME_DELAY_MS),
                                    );
                                }
                            }
                        }
                    }
                }
            }
            HostInputEvent::MouseMoveAbs { x, y } => {
                let norm = self.viewport.surface_to_norm_clamped(x, y);
                self.last_cursor_norm = norm;
                if self.gate == InputGateState::NoFocus {
                    return Ok(());
                }
                if self.gate == InputGateState::MappingActive {
                    self.update_cursor_dependent_controls(norm, now, sink)?;
                }
                if self.direct_pointer_down && !self.is_pointer_locked() {
                    let pan_interval = self.pan_step_interval;
                    let ready = self
                        .direct_pointer_last_emit_at
                        .is_none_or(|t| now >= t + pan_interval);
                    if ready {
                        self.direct_pointer_pending_norm = None;
                        self.direct_pointer_last_emit_at = Some(now);
                        let (gx, gy) = self.viewport.norm_to_guest_px(norm.0, norm.1);
                        self.pool.update(&SlotOwner::DirectPointer, gx, gy, sink)?;
                    } else {
                        self.direct_pointer_pending_norm = Some(norm);
                    }
                }
            }
            HostInputEvent::MouseMoveRel { dx, dy } => {
                if self.gate == InputGateState::MappingActive {
                    self.handle_mouse_rel(dx, dy, false, now, sink)?;
                }
            }
            HostInputEvent::MouseMoveRelPaced { dx, dy } => {
                if self.gate == InputGateState::MappingActive {
                    self.handle_mouse_rel(dx, dy, true, now, sink)?;
                }
            }
            HostInputEvent::Scroll { dx, dy } => {
                if self.gate == InputGateState::MappingActive {
                    self.handle_scroll(dx, dy, now, sink)?;
                }
            }
            HostInputEvent::DirectTouch { kind, id, x, y } => {
                if self.gate == InputGateState::NoFocus {
                    return Ok(());
                }
                // Cap direct physical touch-screen forwarding to 4 concurrent contacts.
                let slot_id = id % 4;
                let owner = SlotOwner::DirectTouch(slot_id);
                let (gx, gy) = self.viewport.surface_to_guest_px(x, y);
                match kind {
                    TouchKind::Begin => {
                        self.pool.begin(owner, gx, gy, sink)?;
                    }
                    TouchKind::Update => {
                        self.pool.update(&owner, gx, gy, sink)?;
                    }
                    TouchKind::End => {
                        self.pool.end_at(&owner, gx, gy, sink)?;
                    }
                    TouchKind::Cancel => {
                        self.pool.cancel(&owner, sink)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// Updates continuous analog stick vectors from `GamepadPoller`.
    pub fn set_gamepad_stick(
        &mut self,
        stick: GamepadStick,
        x: f32,
        y: f32,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        if self.gate != InputGateState::MappingActive {
            return Ok(());
        }
        if let Some(resume_at) = self.script_aim_resume_at {
            if now >= resume_at {
                self.script_aim_resume_at = None;
                self.set_aim_lock(true, now, sink)?;
            }
        }
        let vp = self.viewport;
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            match &mut meta.runtime {
                RuntimeControl::DPad {
                    center,
                    radius,
                    deadzone_radius,
                    gamepad_stick,
                    state,
                    ..
                } if *gamepad_stick == Some(stick) => {
                    let mag = (x * x + y * y).sqrt();
                    let dz_norm = (*deadzone_radius / (*radius).max(0.1)).clamp(0.0, 0.9);
                    if mag < dz_norm {
                        state.analog_vec = (0.0, 0.0);
                    } else {
                        state.analog_vec = (x as f64, y as f64);
                    }
                    let owner = SlotOwner::DPad {
                        control_idx: ctrl_idx,
                    };
                    if has_dpad_input(state) {
                        if !state.touch_active {
                            state.cur_x = center.x as f64;
                            state.cur_y = center.y as f64;
                            state.activated_at = Some(now);
                            state.last_tick_at = Some(now);
                            state.touch_active = true;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(owner, gx, gy, sink)?;
                        }
                        state.last_input_at = Some(now);
                        state.moving = true;
                    } else if state.touch_active {
                        state.touch_active = false;
                        state.moving = false;
                        state.activated_at = None;
                        state.last_input_at = None;
                        self.pool.end(&owner, sink)?;
                    }
                }
                RuntimeControl::AimPanShoot {
                    gamepad_stick,
                    state,
                    ..
                } if *gamepad_stick == Some(stick) => {
                    state.stick_vec = (x, y);
                    state.last_tick_at = Some(now);
                }
                RuntimeControl::GamepadBinding {
                    anchor,
                    mode: GamepadBindingMode::StickDrag,
                    token,
                    radius,
                    axis_sensitivity,
                    active,
                    ..
                } => {
                    let want = match stick {
                        GamepadStick::LeftStick => token.contains("left_stick") || token.contains("ls"),
                        GamepadStick::RightStick => token.contains("right_stick") || token.contains("rs"),
                    };
                    if want {
                        let owner = SlotOwner::Gamepad {
                            control_idx: ctrl_idx,
                        };
                        let mag = (x * x + y * y).sqrt();
                        if mag > 0.01 {
                            let sx = (x * *axis_sensitivity).clamp(-1.0, 1.0) as f64;
                            let sy = (y * *axis_sensitivity).clamp(-1.0, 1.0) as f64;
                            let tx = (anchor.x as f64 + sx * *radius as f64).clamp(0.0, 100.0);
                            let ty = (anchor.y as f64 + sy * *radius as f64).clamp(0.0, 100.0);
                            let (gx, gy) = vp.norm_to_guest_px(tx, ty);
                            if !*active {
                                let (cx, cy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                                self.pool.begin(owner, cx, cy, sink)?;
                                *active = true;
                            }
                            self.pool.update(&owner, gx, gy, sink)?;
                        } else if *active {
                            self.pool.end(&owner, sink)?;
                            *active = false;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Returns the earliest deadline at which `tick()` should be invoked (or `None` when idle).
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.gate == InputGateState::NoFocus {
            return None;
        }
        let mut best: Option<Instant> = None;
        let mut consider = |t: Instant| {
            if best.is_none_or(|b| t < b) {
                best = Some(t);
            }
        };
        if self.direct_pointer_down
            && !self.is_pointer_locked()
            && self.direct_pointer_pending_norm.is_some()
        {
            consider(
                self.direct_pointer_last_emit_at.unwrap_or_else(Instant::now)
                    + self.pan_step_interval,
            );
        }
        if self.gate != InputGateState::MappingActive {
            return best;
        }
        let tick_delta = Duration::from_millis(TICK_STEP_MS);
        if let Some(resume_at) = self.script_aim_resume_at {
            consider(resume_at);
        }

        for meta in &self.controls {
            match &meta.runtime {
                RuntimeControl::RepeatedTap { state, .. } if state.active => {
                    consider(state.next_at);
                }
                RuntimeControl::DPad {
                    state,
                    expiry_time_ms,
                    ..
                } if state.touch_active => {
                    if state.moving {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    }
                    if let (Some(exp), Some(last)) = (expiry_time_ms, state.last_input_at) {
                        consider(last + Duration::from_millis(*exp as u64));
                    }
                }
                RuntimeControl::AimPanShoot {
                    anchor,
                    free_look_anchor,
                    edge_margin_pct,
                    state,
                    ..
                } if state.locked && !state.suspended => {
                    if let Some(rc) = state.recenter_at {
                        consider(rc);
                    } else if let Some(settle) = state.pan_settle_until {
                        consider(settle);
                    } else if state.pan_down
                        && (state.pending_dx.abs() > 1e-4 || state.pending_dy.abs() > 1e-4)
                    {
                        consider(
                            state.last_pan_emit_at.unwrap_or_else(Instant::now)
                                + self.pan_step_interval,
                        );
                    } else if state.stick_vec.0.abs() > 0.01 || state.stick_vec.1.abs() > 0.01 {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    } else if state.pan_down && !state.fire_active {
                        let target_anchor = if state.free_look_active {
                            free_look_anchor.unwrap_or(*anchor)
                        } else {
                            *anchor
                        };
                        let (min_x, max_x, min_y, max_y) =
                            safe_camera_bounds(target_anchor, *edge_margin_pct as f64);
                        if aim_needs_idle_recenter(state.cur_x, state.cur_y, min_x, max_x, min_y, max_y) {
                            if let Some(last) = state.last_move_at {
                                consider(last + Duration::from_millis(AIM_IDLE_RECENTER_MS));
                            }
                        }
                    }
                }
                RuntimeControl::FreeLook { state, .. } if state.active => {
                    if let Some(rc) = state.recenter_at {
                        consider(rc);
                    } else if state.dir_held.iter().any(|&h| h) {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    }
                }
                RuntimeControl::Swipe { state, .. } if state.active && !state.holding_end => {
                    let step = state.last_tick_at.unwrap_or(state.started_at) + tick_delta;
                    let end = state.started_at + Duration::from_millis(state.duration_ms.ceil() as u64);
                    consider(step.min(end));
                }
                RuntimeControl::Zoom { state, .. } if state.active => {
                    if let Some(rel) = state.idle_release_at {
                        consider(rel);
                    }
                    if state.direction != 0.0 {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    }
                }
                RuntimeControl::MobaDPad { state, .. } if state.active => {
                    if let Some(exp) = state.expire_at {
                        consider(exp);
                    }
                    consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                }
                RuntimeControl::MobaSkillPad {
                    state,
                    min_skill_hold_time_ms,
                    ..
                } => match state.phase {
                    SkillPhase::AutoCasting => {
                        let hold = (*min_skill_hold_time_ms as u64).max(AUTO_CAST_HOLD_MS);
                        if let Some(p) = state.phase_at {
                            consider(p + Duration::from_millis(hold));
                        }
                    }
                    SkillPhase::Canceling => {
                        consider(
                            state
                                .last_tick_at
                                .or(state.phase_at)
                                .unwrap_or_else(Instant::now)
                                + tick_delta,
                        );
                    }
                    _ => {}
                },
                RuntimeControl::Rotate { state, .. } if state.active => {
                    consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                }
                RuntimeControl::EdgeScroll { state, .. } if state.active => {
                    if let Some(rc) = state.recenter_at {
                        consider(rc);
                    } else {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    }
                }
                RuntimeControl::Scroll { state, .. } if state.active => {
                    let step = state.last_tick_at.unwrap_or(state.started_at) + tick_delta;
                    let end = state.started_at + Duration::from_millis(state.duration_ms.ceil() as u64);
                    consider(step.min(end));
                }
                RuntimeControl::Tilt {
                    auto_reset, state, ..
                } => {
                    let has_dir = state.dir_held.iter().any(|&h| h);
                    let tilted = state.roll_deg.abs() > 0.05 || state.pitch_deg.abs() > 0.05;
                    if has_dir || (*auto_reset && tilted) {
                        consider(state.last_tick_at.unwrap_or_else(Instant::now) + tick_delta);
                    }
                }
                RuntimeControl::Script { state, .. } => {
                    if let Some(active) = &state.running {
                        let mut blocked = false;
                        if let Some(r) = active.resume_at {
                            consider(r);
                            blocked = true;
                        }
                        if let Some((_, t)) = &active.pending_tap_release {
                            consider(*t);
                            blocked = true;
                        }
                        if let Some(sw) = &active.active_swipe {
                            let step = sw.last_tick_at.unwrap_or(sw.started_at) + tick_delta;
                            let end = sw.started_at + Duration::from_millis(sw.duration_ms.ceil() as u64);
                            consider(step.min(end));
                            blocked = true;
                        }
                        if !blocked {
                            consider(active.started_at);
                        }
                    }
                }
                _ => {}
            }
        }
        best
    }

    /// Advances all time-driven primitives (repeats, D-pad curves, swipes, zooms, scripts, tilt, edge scroll).
    pub fn tick(&mut self, now: Instant, sink: &mut dyn InputSink) -> Result<(), InputError> {
        if self.gate == InputGateState::NoFocus {
            return Ok(());
        }
        if self.direct_pointer_down && !self.is_pointer_locked() {
            if let Some(norm) = self.direct_pointer_pending_norm {
                let pan_interval = self.pan_step_interval;
                let ready = self
                    .direct_pointer_last_emit_at
                    .is_none_or(|t| now >= t + pan_interval);
                if ready {
                    self.direct_pointer_pending_norm = None;
                    self.direct_pointer_last_emit_at = Some(now);
                    let (gx, gy) = self.viewport.norm_to_guest_px(norm.0, norm.1);
                    self.pool.update(&SlotOwner::DirectPointer, gx, gy, sink)?;
                }
            }
        }
        if self.gate != InputGateState::MappingActive {
            return Ok(());
        }
        if let Some(resume_at) = self.script_aim_resume_at {
            if now >= resume_at {
                self.script_aim_resume_at = None;
                self.set_aim_lock(true, now, sink)?;
            }
        }
        let vp = self.viewport;
        let pan_interval = self.pan_step_interval;
        let cursor = self.last_cursor_norm;
        let aim_locked_now = self.is_pointer_locked();
        let mut aim_requests: Vec<ScriptAimAction> = Vec::new();
        let mut overlay_changed = false;

        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            match &mut meta.runtime {
                RuntimeControl::RepeatedTap {
                    anchor,
                    count,
                    delay_ms,
                    repeat_until_release,
                    state,
                    ..
                } if state.active && now >= state.next_at => {
                    let owner = SlotOwner::RepeatedTap {
                        control_idx: ctrl_idx,
                    };
                    let hold_ms = ((*delay_ms as u64) / 2).clamp(4, 20);
                    let gap_ms = (*delay_ms as u64).saturating_sub(hold_ms).max(4);
                    if !state.finger_down {
                        let (gx, gy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                        self.pool.begin(owner, gx, gy, sink)?;
                        state.finger_down = true;
                        state.next_at = now + Duration::from_millis(hold_ms);
                    } else {
                        self.pool.end(&owner, sink)?;
                        state.finger_down = false;
                        state.completed = state.completed.saturating_add(1);
                        let done = if *repeat_until_release {
                            !state.key_held
                        } else {
                            state.completed >= (*count).max(1)
                        };
                        if done {
                            state.active = false;
                            overlay_changed = true;
                        } else {
                            state.next_at = now + Duration::from_millis(gap_ms);
                        }
                    }
                }
                RuntimeControl::DPad {
                    center,
                    radius,
                    speed,
                    activation_delay_ms,
                    activation_speed,
                    expiry_time_ms,
                    speed_modifiers,
                    state,
                    ..
                } if state.touch_active => {
                    let owner = SlotOwner::DPad {
                        control_idx: ctrl_idx,
                    };
                    if let (Some(exp), Some(last)) = (expiry_time_ms, state.last_input_at) {
                        if now >= last + Duration::from_millis(*exp as u64) {
                            self.pool.end(&owner, sink)?;
                            state.touch_active = false;
                            state.moving = false;
                            if !aim_locked_now {
                                overlay_changed = true;
                            }
                            continue;
                        }
                    }
                    let wait_active = state
                        .activated_at
                        .is_some_and(|t| now < t + Duration::from_millis(*activation_delay_ms as u64));
                    if wait_active {
                        state.last_tick_at = Some(now);
                        continue;
                    }
                    // Gate ramp updates on TICK_STEP_MS so 1 kHz mouse-move ticks do not flood the D-pad slot.
                    if let Some(last) = state.last_tick_at {
                        if now < last + Duration::from_millis(TICK_STEP_MS) {
                            continue;
                        }
                    }
                    let (dx, dy) = compute_dpad_dir(state);
                    let active_radius = active_dpad_radius(*radius, speed_modifiers, &state.mod_held) as f64;
                    let tx = (center.x as f64 + dx * active_radius).clamp(0.0, 100.0);
                    let ty = (center.y as f64 + dy * active_radius).clamp(0.0, 100.0);
                    let dt = state
                        .last_tick_at
                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                        .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                    state.last_tick_at = Some(now);

                    let move_speed = if (state.cur_x - center.x as f64).hypot(state.cur_y - center.y as f64) < 0.25
                        && *activation_speed > 0.0
                    {
                        *activation_speed as f64
                    } else {
                        (*speed as f64).max(1.0)
                    };
                    let step = move_speed * dt.max(0.001);
                    let prev_x = state.cur_x;
                    let prev_y = state.cur_y;
                    let rx = tx - state.cur_x;
                    let ry = ty - state.cur_y;
                    let dist = rx.hypot(ry);
                    if dist <= step || dist < 1e-4 {
                        state.cur_x = tx;
                        state.cur_y = ty;
                        state.moving = false;
                    } else {
                        state.cur_x += (rx / dist) * step;
                        state.cur_y += (ry / dist) * step;
                        state.moving = true;
                    }
                    if (state.cur_x - prev_x).abs() > 1e-4 || (state.cur_y - prev_y).abs() > 1e-4 {
                        let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                        self.pool.update(&owner, gx, gy, sink)?;
                    }
                }
                RuntimeControl::AimPanShoot {
                    anchor,
                    sensitivity_x,
                    sensitivity_ratio_y,
                    edge_margin_pct,
                    recenter_delay_ms,
                    free_look_anchor,
                    ads_multiplier,
                    gamepad_sensitivity,
                    state,
                    ..
                } if state.locked && !state.suspended => {
                    if let Some(rc) = state.recenter_at {
                        if now >= rc {
                            state.recenter_at = None;
                            let target_anchor = if state.free_look_active {
                                free_look_anchor.unwrap_or(*anchor)
                            } else {
                                *anchor
                            };
                            let (min_x, max_x, min_y, max_y) =
                                safe_camera_bounds(target_anchor, *edge_margin_pct as f64);
                            let (ax, ay) = compute_recenter_anchor(
                                target_anchor,
                                min_x,
                                max_x,
                                min_y,
                                max_y,
                                state.recenter_dir,
                            );
                            state.recenter_dir = (0, 0);
                            state.cur_x = ax;
                            state.cur_y = ay;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            let owner = SlotOwner::AimPan {
                                control_idx: ctrl_idx,
                            };
                            // Emit Begin alone on this tick; defer any queued delta until the settle
                            // window elapses so aim smoothing never sees an infinite-velocity jump.
                            self.pool
                                .begin_excluding_slot(owner, gx, gy, state.last_pan_slot, sink)?;
                            state.pan_down = true;
                            if state.pending_dx.abs() > 1e-4 || state.pending_dy.abs() > 1e-4 {
                                state.last_pan_emit_at = None;
                                state.pan_settle_until =
                                    Some(now + Duration::from_millis(AIM_RECENTER_SETTLE_MS));
                            } else {
                                state.last_pan_emit_at = Some(now);
                                state.pan_settle_until = None;
                            }
                        }
                    } else if state.pan_settle_until.is_some_and(|t| now < t) {
                        // Waiting for post-recenter settle window before sending the first Update.
                    } else if state.pan_down
                        && (state.pending_dx.abs() > 1e-4 || state.pending_dy.abs() > 1e-4)
                    {
                        state.pan_settle_until = None;
                        let due_at = state.last_pan_emit_at.map(|t| t + pan_interval);
                        let ready = due_at.is_none_or(|d| now >= d);
                        if ready {
                            state.last_tick_at = Some(now);
                            let mag = state.pending_dx.hypot(state.pending_dy);
                            let step_ms = pan_interval.as_secs_f64() * 1000.0;
                            let max_step = if state.pending_from_recenter {
                                (state.ema_vel_pct_per_ms * 1.25 * step_ms).clamp(
                                    AIM_MIN_DRAIN_VEL_PCT_PER_MS * step_ms,
                                    AIM_MAX_DRAIN_VEL_PCT_PER_MS * step_ms,
                                )
                            } else {
                                AIM_MAX_DRAIN_VEL_PCT_PER_MS * step_ms
                            };
                            let (step_dx, step_dy) = if mag > max_step {
                                let ratio = max_step / mag;
                                (state.pending_dx * ratio, state.pending_dy * ratio)
                            } else {
                                (state.pending_dx, state.pending_dy)
                            };
                            state.pending_dx -= step_dx;
                            state.pending_dy -= step_dy;
                            if state.pending_dx.abs() <= 1e-4 && state.pending_dy.abs() <= 1e-4 {
                                state.pending_dx = 0.0;
                                state.pending_dy = 0.0;
                                state.pending_from_recenter = false;
                            }
                            let target_anchor = if state.free_look_active {
                                free_look_anchor.unwrap_or(*anchor)
                            } else {
                                *anchor
                            };
                            apply_pan_step_direct(
                                ctrl_idx,
                                target_anchor,
                                step_dx,
                                step_dy,
                                *edge_margin_pct as f64,
                                *recenter_delay_ms,
                                pan_interval,
                                now,
                                &vp,
                                state,
                                &mut self.pool,
                                sink,
                            )?;
                            if state.pan_down {
                                if let Some(d) = due_at {
                                    let next_base =
                                        d.max(now.checked_sub(pan_interval).unwrap_or(d));
                                    state.last_pan_emit_at = Some(next_base);
                                }
                            }
                        }
                    } else if state.stick_vec.0.abs() > 0.01 || state.stick_vec.1.abs() > 0.01 {
                        state.pan_settle_until = None;
                        let prev_tick_at = state.last_tick_at;
                        let dt = prev_tick_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                        state.last_tick_at = Some(now);
                        let ads_mul = if state.ads_active {
                            *ads_multiplier as f64
                        } else {
                            1.0
                        };
                        let aspect = (vp.guest_width as f64 / vp.guest_height.max(1) as f64).clamp(0.4, 3.0);
                        let sx = *sensitivity_x as f64 * *gamepad_sensitivity as f64 * ads_mul * 45.0 * dt;
                        let sy = sx * *sensitivity_ratio_y as f64 * aspect;
                        let dx = state.stick_vec.0 as f64 * sx;
                        let dy = state.stick_vec.1 as f64 * sy;
                        apply_pan_delta(
                            ctrl_idx,
                            if state.free_look_active {
                                free_look_anchor.unwrap_or(*anchor)
                            } else {
                                *anchor
                            },
                            dx,
                            dy,
                            *edge_margin_pct as f64,
                            *recenter_delay_ms,
                            pan_interval,
                            false,
                            prev_tick_at,
                            now,
                            &vp,
                            state,
                            &mut self.pool,
                            sink,
                        )?;
                    } else if state.pan_down {
                        state.pan_settle_until = None;
                        if !state.fire_active {
                            let target_anchor = if state.free_look_active {
                                free_look_anchor.unwrap_or(*anchor)
                            } else {
                                *anchor
                            };
                            let (min_x, max_x, min_y, max_y) =
                                safe_camera_bounds(target_anchor, *edge_margin_pct as f64);
                            let near_edge = aim_needs_idle_recenter(
                                state.cur_x,
                                state.cur_y,
                                min_x,
                                max_x,
                                min_y,
                                max_y,
                            );
                            if near_edge
                                && state
                                    .last_move_at
                                    .is_some_and(|t| now >= t + Duration::from_millis(AIM_IDLE_RECENTER_MS))
                            {
                                let owner = SlotOwner::AimPan {
                                    control_idx: ctrl_idx,
                                };
                                state.last_pan_slot = self.pool.slot_of(&owner);
                                self.pool.end(&owner, sink)?;
                                state.pan_down = false;
                                state.recenter_dir = (0, 0);
                                state.recenter_at =
                                    Some(now + Duration::from_millis(AIM_RECENTER_MIN_GAP_MS));
                            }
                        }
                    } else {
                        state.pan_settle_until = None;
                    }
                }
                RuntimeControl::FreeLook {
                    anchor,
                    speed,
                    edge_reset_ms,
                    state,
                    ..
                } if state.active => {
                    let owner = SlotOwner::FreeLook {
                        control_idx: ctrl_idx,
                    };
                    if let Some(rc) = state.recenter_at {
                        if now >= rc {
                            state.recenter_at = None;
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool
                                .begin_excluding_slot(owner, gx, gy, state.last_pan_slot, sink)?;
                        }
                    } else if state.dir_held.iter().any(|&h| h) {
                        let dt = state
                            .last_tick_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                        state.last_tick_at = Some(now);
                        let (mut dx, mut dy) = dirs_to_vec(state.dir_held);
                        let scale = (*speed as f64) * dt;
                        dx *= scale;
                        dy *= scale;
                        let nx = state.cur_x + dx;
                        let ny = state.cur_y + dy;
                        if !(2.0..=98.0).contains(&nx) || !(2.0..=98.0).contains(&ny) {
                            state.last_pan_slot = self.pool.slot_of(&owner);
                            self.pool.end(&owner, sink)?;
                            if *edge_reset_ms == 0 {
                                state.cur_x = anchor.x as f64;
                                state.cur_y = anchor.y as f64;
                                let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                                self.pool
                                    .begin_excluding_slot(owner, gx, gy, state.last_pan_slot, sink)?;
                            } else {
                                state.recenter_at = Some(now + Duration::from_millis(*edge_reset_ms as u64));
                            }
                        } else {
                            state.cur_x = nx;
                            state.cur_y = ny;
                            let (gx, gy) = vp.norm_to_guest_px(nx, ny);
                            self.pool.update(&owner, gx, gy, sink)?;
                        }
                    }
                }
                RuntimeControl::Swipe {
                    start,
                    end,
                    hold,
                    state,
                    ..
                } if state.active && !state.holding_end => {
                    state.last_tick_at = Some(now);
                    let elapsed = now.saturating_duration_since(state.started_at).as_secs_f64() * 1000.0;
                    let t = (elapsed / state.duration_ms.max(1.0)).clamp(0.0, 1.0);
                    let eased = ease_out_quad(t);
                    let ix = (start.x as f64 + (end.x - start.x) as f64 * eased).clamp(0.0, 100.0);
                    let iy = (start.y as f64 + (end.y - start.y) as f64 * eased).clamp(0.0, 100.0);
                    state.cur_x = ix;
                    state.cur_y = iy;
                    let (gx, gy) = vp.norm_to_guest_px(ix, iy);
                    let owner = SlotOwner::Swipe {
                        control_idx: ctrl_idx,
                    };
                    self.pool.update(&owner, gx, gy, sink)?;
                    if t >= 1.0 {
                        if *hold && state.key_held {
                            state.holding_end = true;
                        } else {
                            self.pool.end_at(&owner, gx, gy, sink)?;
                            state.active = false;
                            state.last_tick_at = None;
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::Zoom {
                    center,
                    spread_a,
                    spread_b,
                    speed,
                    amplitude,
                    acceleration,
                    state,
                    ..
                } if state.active => {
                    if let Some(rel) = state.idle_release_at {
                        if now >= rel {
                            release_zoom_slots(ctrl_idx, &mut self.pool, sink)?;
                            state.active = false;
                            state.direction = 0.0;
                            state.idle_release_at = None;
                            overlay_changed = true;
                            continue;
                        }
                    }
                    if state.direction != 0.0 {
                        let dt = state
                            .last_tick_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                        state.last_tick_at = Some(now);
                        let rate = (*speed as f64) * (*acceleration as f64).max(0.1) * 1.6;
                        state.progress = (state.progress + state.direction * rate * dt).clamp(0.0, 1.0);
                        update_zoom_slots(ctrl_idx, *center, *spread_a, *spread_b, *amplitude, state.progress, &vp, &mut self.pool, sink)?;
                    }
                }
                RuntimeControl::MobaDPad {
                    center,
                    radius,
                    dpad_speed,
                    state,
                    ..
                } if state.active => {
                    let owner = SlotOwner::MobaDPad {
                        control_idx: ctrl_idx,
                    };
                    if let Some(exp) = state.expire_at {
                        if now >= exp && !state.key_held {
                            self.pool.end(&owner, sink)?;
                            state.active = false;
                            state.expire_at = None;
                            overlay_changed = true;
                            continue;
                        }
                    }
                    let dt = state
                        .last_tick_at
                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                        .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                    state.last_tick_at = Some(now);
                    let tx = (center.x as f64 + state.target_dx * *radius as f64).clamp(0.0, 100.0);
                    let ty = (center.y as f64 + state.target_dy * *radius as f64).clamp(0.0, 100.0);
                    let step = (*dpad_speed as f64).max(1.0) * dt;
                    let prev_x = state.cur_x;
                    let prev_y = state.cur_y;
                    let rx = tx - state.cur_x;
                    let ry = ty - state.cur_y;
                    let dist = rx.hypot(ry);
                    if dist <= step || dist < 1e-4 {
                        state.cur_x = tx;
                        state.cur_y = ty;
                    } else {
                        state.cur_x += (rx / dist) * step;
                        state.cur_y += (ry / dist) * step;
                    }
                    if (state.cur_x - prev_x).abs() > 1e-4 || (state.cur_y - prev_y).abs() > 1e-4 {
                        let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                        self.pool.update(&owner, gx, gy, sink)?;
                    }
                }
                RuntimeControl::MobaSkillPad {
                    min_skill_hold_time_ms,
                    cancel_anchor,
                    cancel_speed,
                    state,
                    ..
                } => match state.phase {
                    SkillPhase::AutoCasting => {
                        let hold = (*min_skill_hold_time_ms as u64).max(AUTO_CAST_HOLD_MS);
                        if state
                            .phase_at
                            .is_some_and(|t| now >= t + Duration::from_millis(hold))
                        {
                            let owner = SlotOwner::MobaSkill {
                                control_idx: ctrl_idx,
                            };
                            self.pool.end(&owner, sink)?;
                            state.phase = SkillPhase::Idle;
                            state.phase_at = None;
                            state.last_tick_at = None;
                            overlay_changed = true;
                        }
                    }
                    SkillPhase::Canceling => {
                        state.last_tick_at = Some(now);
                        let owner = SlotOwner::MobaSkill {
                            control_idx: ctrl_idx,
                        };
                        let target = cancel_anchor.unwrap_or(Point2D::new(state.cur_x as f32, state.cur_y as f32));
                        let dist = (target.x as f64 - state.cancel_start_x)
                            .hypot(target.y as f64 - state.cancel_start_y);
                        let dur_ms = (dist / (*cancel_speed as f64).max(10.0) * 1000.0).max(16.0);
                        let elapsed = state
                            .phase_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64() * 1000.0)
                            .unwrap_or(dur_ms);
                        let frac = (elapsed / dur_ms).clamp(0.0, 1.0);
                        let ix = state.cancel_start_x + (target.x as f64 - state.cancel_start_x) * frac;
                        let iy = state.cancel_start_y + (target.y as f64 - state.cancel_start_y) * frac;
                        state.cur_x = ix;
                        state.cur_y = iy;
                        let (gx, gy) = vp.norm_to_guest_px(ix, iy);
                        self.pool.update(&owner, gx, gy, sink)?;
                        if frac >= 1.0 {
                            self.pool.end_at(&owner, gx, gy, sink)?;
                            state.phase = SkillPhase::Idle;
                            state.phase_at = None;
                            state.last_tick_at = None;
                            overlay_changed = true;
                        }
                    }
                    _ => {}
                },
                RuntimeControl::Rotate {
                    center,
                    radius,
                    speed,
                    activation_delay_ms,
                    state,
                    ..
                } if state.active => {
                    let wait = state
                        .activated_at
                        .is_some_and(|t| now < t + Duration::from_millis(*activation_delay_ms as u64));
                    if wait {
                        state.last_tick_at = Some(now);
                        continue;
                    }
                    let dt = state
                        .last_tick_at
                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                        .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                    state.last_tick_at = Some(now);
                    let dir = (state.cw_held as i32 - state.ccw_held as i32) as f64;
                    if dir != 0.0 {
                        state.angle_deg = (state.angle_deg + dir * *speed as f64 * dt) % 360.0;
                        update_rotate_slots(ctrl_idx, *center, *radius, state.angle_deg, &vp, &mut self.pool, sink)?;
                    }
                }
                RuntimeControl::EdgeScroll {
                    center,
                    velocity_x,
                    velocity_y,
                    reset_delay_ms,
                    speed_up_factor,
                    speed_up_wait_ms,
                    state,
                    ..
                } if state.active => {
                    let owner = SlotOwner::EdgeScroll {
                        control_idx: ctrl_idx,
                    };
                    if let Some(rc) = state.recenter_at {
                        if now >= rc {
                            state.recenter_at = None;
                            state.cur_x = center.x as f64;
                            state.cur_y = center.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(owner, gx, gy, sink)?;
                        }
                    } else {
                        let dt = state
                            .last_tick_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                        state.last_tick_at = Some(now);
                        let mul = if state
                            .hover_started_at
                            .is_some_and(|t| now >= t + Duration::from_millis(*speed_up_wait_ms as u64))
                        {
                            *speed_up_factor as f64
                        } else {
                            1.0
                        };
                        let nx = state.cur_x + state.dir_x * *velocity_x as f64 * mul * dt;
                        let ny = state.cur_y + state.dir_y * *velocity_y as f64 * mul * dt;
                        if !(2.0..=98.0).contains(&nx) || !(2.0..=98.0).contains(&ny) {
                            self.pool.end(&owner, sink)?;
                            state.recenter_at = Some(now + Duration::from_millis(*reset_delay_ms as u64));
                        } else {
                            state.cur_x = nx;
                            state.cur_y = ny;
                            let (gx, gy) = vp.norm_to_guest_px(nx, ny);
                            self.pool.update(&owner, gx, gy, sink)?;
                        }
                    }
                }
                RuntimeControl::Scroll { state, .. } if state.active => {
                    state.last_tick_at = Some(now);
                    let elapsed = now.saturating_duration_since(state.started_at).as_secs_f64() * 1000.0;
                    let t = (elapsed / state.duration_ms.max(1.0)).clamp(0.0, 1.0);
                    let ix = state.start_x + (state.end_x - state.start_x) * t;
                    let iy = state.start_y + (state.end_y - state.start_y) * t;
                    let (gx, gy) = vp.norm_to_guest_px(ix, iy);
                    let owner = SlotOwner::Scroll {
                        control_idx: ctrl_idx,
                    };
                    self.pool.update(&owner, gx, gy, sink)?;
                    if t >= 1.0 {
                        self.pool.end_at(&owner, gx, gy, sink)?;
                        state.active = false;
                        state.last_tick_at = None;
                    }
                }
                RuntimeControl::Tilt {
                    max_angle_deg,
                    speed,
                    auto_reset,
                    state,
                    ..
                } => {
                    let dt = state
                        .last_tick_at
                        .map(|t| now.saturating_duration_since(t).as_secs_f64())
                        .unwrap_or(TICK_STEP_MS as f64 / 1000.0);
                    state.last_tick_at = Some(now);
                    let has_dir = state.dir_held.iter().any(|&h| h);
                    if !has_dir && !*auto_reset {
                        continue;
                    }
                    let (dx, dy) = dirs_to_vec(state.dir_held);
                    let target_roll = dx * *max_angle_deg as f64;
                    let target_pitch = dy * *max_angle_deg as f64;
                    let step = (*speed as f64) * dt;
                    state.roll_deg = move_toward(state.roll_deg, target_roll, step);
                    state.pitch_deg = move_toward(state.pitch_deg, target_pitch, step);
                    let rr = state.roll_deg.to_radians();
                    let pr = state.pitch_deg.to_radians();
                    let tx = (GRAVITY_MPS2 * rr.sin()) as f32;
                    let ty = (GRAVITY_MPS2 * pr.sin()) as f32;
                    let tz = (GRAVITY_MPS2 * rr.cos() * pr.cos()) as f32;
                    if (tx - state.last_emitted.0).abs() > TILT_EPSILON
                        || (ty - state.last_emitted.1).abs() > TILT_EPSILON
                        || (tz - state.last_emitted.2).abs() > TILT_EPSILON
                    {
                        state.last_emitted = (tx, ty, tz);
                        sink.send(GuestInputEvent::Tilt { x: tx, y: ty, z: tz })?;
                    }
                }
                RuntimeControl::Script { state, .. } => {
                    if let Some(req) = advance_script(ctrl_idx, state, now, cursor, &vp, &mut self.pool, sink)? {
                        aim_requests.push(req);
                    }
                }
                _ => {}
            }
        }

        for req in aim_requests {
            match req {
                ScriptAimAction::Enter => self.set_aim_lock(true, now, sink)?,
                ScriptAimAction::Exit => self.set_aim_lock(false, now, sink)?,
                ScriptAimAction::Toggle => self.toggle_aim_lock(now, sink)?,
                ScriptAimAction::ToggleSuspend { resume_rect } => {
                    if self.is_pointer_locked() {
                        self.set_aim_lock(false, now, sink)?;
                        self.script_aim_suspended = true;
                        self.script_aim_resume_rect = resume_rect;
                    } else if self.script_aim_resume_at.is_some() {
                        // Cancel a pending close-button auto-lock so rapid X + B keeps the cursor shown.
                        self.script_aim_resume_at = None;
                        self.script_aim_suspended = true;
                        self.script_aim_resume_rect = resume_rect;
                    } else if self.script_aim_suspended {
                        self.script_aim_suspended = false;
                        self.script_aim_resume_rect = None;
                        self.set_aim_lock(true, now, sink)?;
                    }
                }
            }
        }

        if overlay_changed {
            self.overlay_dirty = true;
        }
        Ok(())
    }

    fn recompute_gate(&mut self, sink: &mut dyn InputSink) -> Result<(), InputError> {
        let next = if !self.focused {
            InputGateState::NoFocus
        } else if self.bypass || !self.has_active_profile {
            InputGateState::RawBypass
        } else if self.ime_active {
            InputGateState::TextImeAutoSuspend
        } else {
            InputGateState::MappingActive
        };

        if next != self.gate {
            let prev = self.gate;
            self.gate = next;
            if prev == InputGateState::MappingActive {
                self.release_all_mapped(sink)?;
            }
            if next == InputGateState::NoFocus {
                self.release_forwarded_keys(sink)?;
                self.pressed_tokens.clear();
                self.direct_pointer_down = false;
                self.direct_pointer_down_norm = None;
                self.direct_pointer_last_emit_at = None;
                self.direct_pointer_pending_norm = None;
                self.pool.release_all(sink)?;
            }
            self.refresh_aim_lock_cache();
            self.overlay_dirty = true;
            self.overlay_layout_dirty = true;
        }
        Ok(())
    }

    fn release_forwarded_keys(&mut self, sink: &mut dyn InputSink) -> Result<(), InputError> {
        self.forwarded_qcode_by_phys.clear();
        self.text_consumed_keys.clear();
        for qcode in self.forwarded_qcodes.drain() {
            sink.send(GuestInputEvent::Key { qcode, down: false })?;
        }
        Ok(())
    }

    fn release_all_mapped(&mut self, sink: &mut dyn InputSink) -> Result<(), InputError> {
        self.exclusive_until = None;
        self.script_aim_suspended = false;
        self.script_aim_resume_rect = None;
        self.script_aim_resume_at = None;
        self.direct_pointer_down = false;
        self.direct_pointer_down_norm = None;
        self.direct_pointer_last_emit_at = None;
        self.direct_pointer_pending_norm = None;
        self.pool.release_all(sink)?;
        for meta in &mut self.controls {
            match &mut meta.runtime {
                RuntimeControl::Tap { active, .. } => *active = false,
                RuntimeControl::RepeatedTap { state, .. } => {
                    state.active = false;
                    state.key_held = false;
                    state.finger_down = false;
                }
                RuntimeControl::DPad { state, .. } => {
                    state.dir_held = [false; 4];
                    state.mod_held.fill(false);
                    state.analog_vec = (0.0, 0.0);
                    state.touch_active = false;
                    state.moving = false;
                    state.activated_at = None;
                    state.last_input_at = None;
                }
                RuntimeControl::AimPanShoot { state, .. } => {
                    state.locked = false;
                    state.suspended = false;
                    state.ads_active = false;
                    state.free_look_active = false;
                    state.fire_active = false;
                    state.pan_down = false;
                    state.recenter_at = None;
                    state.pan_settle_until = None;
                    state.pending_dx = 0.0;
                    state.pending_dy = 0.0;
                    state.pending_from_recenter = false;
                    state.recenter_dir = (0, 0);
                    state.ema_vel_pct_per_ms = 0.0;
                    state.last_pan_emit_at = None;
                    state.stick_vec = (0.0, 0.0);
                }
                RuntimeControl::FreeLook { state, .. } => {
                    state.active = false;
                    state.dir_held = [false; 4];
                    state.recenter_at = None;
                }
                RuntimeControl::Swipe { state, .. } => {
                    state.active = false;
                    state.key_held = false;
                    state.holding_end = false;
                    state.last_tick_at = None;
                }
                RuntimeControl::Zoom { state, .. } => {
                    state.active = false;
                    state.in_held = false;
                    state.out_held = false;
                    state.direction = 0.0;
                    state.idle_release_at = None;
                }
                RuntimeControl::MobaDPad { state, .. } => {
                    state.active = false;
                    state.key_held = false;
                    state.expire_at = None;
                }
                RuntimeControl::MobaSkillPad { state, .. } => {
                    state.phase = SkillPhase::Idle;
                    state.phase_at = None;
                    state.last_tick_at = None;
                }
                RuntimeControl::Rotate { state, .. } => {
                    state.active = false;
                    state.cw_held = false;
                    state.ccw_held = false;
                }
                RuntimeControl::EdgeScroll { state, .. } => {
                    state.active = false;
                    state.recenter_at = None;
                    state.hover_started_at = None;
                }
                RuntimeControl::Scroll { state, .. } => {
                    state.active = false;
                    state.last_tick_at = None;
                }
                RuntimeControl::Tilt { state, .. } => {
                    state.dir_held = [false; 4];
                    if state.roll_deg.abs() > 0.05 || state.pitch_deg.abs() > 0.05 {
                        state.roll_deg = 0.0;
                        state.pitch_deg = 0.0;
                        state.last_emitted = (0.0, 0.0, GRAVITY_MPS2 as f32);
                        sink.send(GuestInputEvent::Tilt {
                            x: 0.0,
                            y: 0.0,
                            z: GRAVITY_MPS2 as f32,
                        })?;
                    }
                }
                RuntimeControl::Script { state, .. } => {
                    if let Some(active) = state.running.take() {
                        for qcode in active.held_keys {
                            sink.send(GuestInputEvent::Key { qcode, down: false })?;
                        }
                    }
                }
                RuntimeControl::GamepadBinding { active, .. } => *active = false,
            }
        }
        self.refresh_aim_lock_cache();
        Ok(())
    }

    fn handle_key_down(
        &mut self,
        raw_key: &str,
        explicit_qcode: Option<u32>,
        layout_qcode: Option<u32>,
        text_char: Option<char>,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let phys_qcode = explicit_qcode.or_else(|| canonical_name_to_qnum(raw_key));
        if phys_qcode.is_some_and(is_host_meta_qnum) || layout_qcode.is_some_and(is_host_meta_qnum) {
            return Ok(());
        }
        match self.gate {
            InputGateState::NoFocus => return Ok(()),
            InputGateState::TextImeAutoSuspend | InputGateState::RawBypass => {
                if self.ime_active {
                    if let Some(ch) = text_char {
                        if let Some(pq) = phys_qcode {
                            self.text_consumed_keys.insert(pq);
                        }
                        let mut buf = [0u8; 4];
                        let s = ch.encode_utf8(&mut buf);
                        sink.send(GuestInputEvent::Text(s.to_owned()))?;
                        return Ok(());
                    }
                }
                if let Some(qc) = layout_qcode.or(phys_qcode) {
                    if let Some(pq) = phys_qcode {
                        self.forwarded_qcode_by_phys.insert(pq, qc);
                    }
                    self.forwarded_qcodes.insert(qc);
                    sink.send(GuestInputEvent::Key { qcode: qc, down: true })?;
                }
                return Ok(());
            }
            InputGateState::MappingActive => {}
        }

        let token = normalize_binding_token_cow(raw_key);
        let is_repeat = !self.pressed_tokens.insert(token.clone());
        if is_repeat {
            return Ok(());
        }

        let consumed = self.dispatch_token_down(token.as_ref(), now, sink)?;
        if !consumed && self.scheme_file.unmapped_key_policy == UnmappedKeyPolicy::Forward {
            if let Some(qc) = phys_qcode {
                self.forwarded_qcode_by_phys.insert(qc, qc);
                self.forwarded_qcodes.insert(qc);
                sink.send(GuestInputEvent::Key { qcode: qc, down: true })?;
            }
        }
        Ok(())
    }

    fn handle_key_up(
        &mut self,
        raw_key: &str,
        explicit_qcode: Option<u32>,
        layout_qcode: Option<u32>,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let phys_qcode = explicit_qcode.or_else(|| canonical_name_to_qnum(raw_key));
        if phys_qcode.is_some_and(is_host_meta_qnum) || layout_qcode.is_some_and(is_host_meta_qnum) {
            return Ok(());
        }
        if let Some(pq) = phys_qcode {
            if self.text_consumed_keys.remove(&pq) {
                return Ok(());
            }
        }
        match self.gate {
            InputGateState::NoFocus => return Ok(()),
            InputGateState::TextImeAutoSuspend | InputGateState::RawBypass => {
                let release_qc = phys_qcode
                    .and_then(|pq| self.forwarded_qcode_by_phys.remove(&pq))
                    .or(layout_qcode)
                    .or(phys_qcode);
                if let Some(qc) = release_qc {
                    self.forwarded_qcodes.remove(&qc);
                    sink.send(GuestInputEvent::Key {
                        qcode: qc,
                        down: false,
                    })?;
                }
                return Ok(());
            }
            InputGateState::MappingActive => {}
        }

        let token = normalize_binding_token_cow(raw_key);
        self.pressed_tokens.remove(token.as_ref());
        let _consumed = self.dispatch_token_up(token.as_ref(), now, sink)?;
        if let Some(pq) = phys_qcode {
            let release_qc = self.forwarded_qcode_by_phys.remove(&pq).unwrap_or(pq);
            if self.forwarded_qcodes.remove(&release_qc) {
                sink.send(GuestInputEvent::Key {
                    qcode: release_qc,
                    down: false,
                })?;
            }
        }
        Ok(())
    }

    fn dispatch_token_down(
        &mut self,
        token: &str,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let vp = self.viewport;
        let cursor = self.last_cursor_norm;
        let aim_locked_now = self.is_pointer_locked();
        let exclusive_active = self.exclusive_until.is_some_and(|t| now < t);
        let mut consumed = false;
        let mut stop_moba_dpad = false;
        let mut cancel_other_skills: Option<usize> = None;
        let mut new_exclusive: Option<Instant> = None;
        let mut started_script = false;
        let mut cleared_script_aim = false;
        let mut overlay_changed = false;

        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            let mut fired = false;
            match &mut meta.runtime {
                RuntimeControl::Tap {
                    anchor,
                    bindings,
                    active,
                    ..
                } => {
                    if !*active && !exclusive_active && any_matches_press(bindings, token, &self.pressed_tokens) {
                        *active = true;
                        let (gx, gy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                        self.pool.begin(
                            SlotOwner::Tap {
                                control_idx: ctrl_idx,
                            },
                            gx,
                            gy,
                            sink,
                        )?;
                        fired = true;
                        if !aim_locked_now {
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::RepeatedTap {
                    anchor,
                    bindings,
                    delay_ms,
                    state,
                    ..
                } => {
                    if !exclusive_active && any_matches_press(bindings, token, &self.pressed_tokens) {
                        state.key_held = true;
                        if !state.active {
                            state.active = true;
                            state.completed = 0;
                            let hold_ms = ((*delay_ms as u64) / 2).clamp(4, 20);
                            let (gx, gy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                            self.pool.begin(
                                SlotOwner::RepeatedTap {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            state.finger_down = true;
                            state.next_at = now + Duration::from_millis(hold_ms);
                            overlay_changed = true;
                        }
                        fired = true;
                    }
                }
                RuntimeControl::DPad {
                    center,
                    dir_bindings,
                    speed_modifiers,
                    state,
                    ..
                } => {
                    for (didx, b) in dir_bindings.iter().enumerate() {
                        if any_matches_press(b, token, &self.pressed_tokens) {
                            state.dir_held[didx] = true;
                            fired = true;
                        }
                    }
                    for (midx, (b, _)) in speed_modifiers.iter().enumerate() {
                        if any_matches_press(b, token, &self.pressed_tokens) {
                            state.mod_held[midx] = true;
                            state.moving = true;
                            fired = true;
                        }
                    }
                    if fired && has_dpad_input(state) {
                        let owner = SlotOwner::DPad {
                            control_idx: ctrl_idx,
                        };
                        if !state.touch_active {
                            state.cur_x = center.x as f64;
                            state.cur_y = center.y as f64;
                            state.activated_at = Some(now);
                            state.touch_active = true;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(owner, gx, gy, sink)?;
                            if !aim_locked_now {
                                overlay_changed = true;
                            }
                        }
                        state.last_input_at = Some(now);
                        state.last_tick_at = Some(now);
                        state.moving = true;
                    }
                }
                RuntimeControl::AimPanShoot {
                    anchor,
                    toggle_bindings,
                    suspend_bindings,
                    edge_margin_pct,
                    recenter_delay_ms,
                    fire_anchor,
                    fire_bindings,
                    free_look_anchor,
                    free_look_bindings,
                    ads_bindings,
                    ads_hold_mode,
                    state,
                    ..
                } => {
                    if any_matches_press(toggle_bindings, token, &self.pressed_tokens) {
                        cleared_script_aim = true;
                        state.locked = !state.locked;
                        state.suspended = false;
                        state.free_look_active = false;
                        state.recenter_at = None;
                        state.pan_settle_until = None;
                        state.pending_dx = 0.0;
                        state.pending_dy = 0.0;
                        state.pending_from_recenter = false;
                        state.recenter_dir = (0, 0);
                        state.ema_vel_pct_per_ms = 0.0;
                        let pan_owner = SlotOwner::AimPan {
                            control_idx: ctrl_idx,
                        };
                        if state.locked {
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(pan_owner, gx, gy, sink)?;
                            state.pan_down = true;
                            state.last_pan_emit_at = None;
                        } else {
                            self.pool.end(&pan_owner, sink)?;
                            state.pan_down = false;
                            state.last_pan_emit_at = None;
                            if state.fire_active {
                                state.fire_active = false;
                                self.pool.end(
                                    &SlotOwner::AimFire {
                                        control_idx: ctrl_idx,
                                    },
                                    sink,
                                )?;
                            }
                        }
                        fired = true;
                        overlay_changed = true;
                    } else if state.locked && any_matches_press(suspend_bindings, token, &self.pressed_tokens) {
                        state.suspended = true;
                        state.recenter_at = None;
                        state.pan_settle_until = None;
                        state.pending_dx = 0.0;
                        state.pending_dy = 0.0;
                        state.pending_from_recenter = false;
                        state.recenter_dir = (0, 0);
                        state.ema_vel_pct_per_ms = 0.0;
                        state.last_pan_emit_at = None;
                        if state.pan_down {
                            self.pool.end(
                                &SlotOwner::AimPan {
                                    control_idx: ctrl_idx,
                                },
                                sink,
                            )?;
                            state.pan_down = false;
                        }
                        fired = true;
                        overlay_changed = true;
                    } else if state.locked && !state.suspended {
                        if let Some(fa) = fire_anchor {
                            if !state.fire_active && any_matches_press(fire_bindings, token, &self.pressed_tokens) {
                                // Flush pending aimed pan delta before firing so flick-shots land
                                // on the exact aimed coordinate instead of trailing behind the click.
                                if state.pan_down
                                    && state.recenter_at.is_none()
                                    && state.pan_settle_until.is_none()
                                    && (state.pending_dx.abs() > 1e-4
                                        || state.pending_dy.abs() > 1e-4)
                                {
                                    let fdx = state.pending_dx;
                                    let fdy = state.pending_dy;
                                    state.pending_dx = 0.0;
                                    state.pending_dy = 0.0;
                                    state.pending_from_recenter = false;
                                    let target_anchor = if state.free_look_active {
                                        free_look_anchor.unwrap_or(*anchor)
                                    } else {
                                        *anchor
                                    };
                                    apply_pan_step_direct(
                                        ctrl_idx,
                                        target_anchor,
                                        fdx,
                                        fdy,
                                        *edge_margin_pct as f64,
                                        *recenter_delay_ms,
                                        self.pan_step_interval,
                                        now,
                                        &vp,
                                        state,
                                        &mut self.pool,
                                        sink,
                                    )?;
                                }
                                let (gx, gy) = vp.norm_to_guest_px(fa.x as f64, fa.y as f64);
                                self.pool.begin(
                                    SlotOwner::AimFire {
                                        control_idx: ctrl_idx,
                                    },
                                    gx,
                                    gy,
                                    sink,
                                )?;
                                state.fire_active = true;
                                fired = true;
                            }
                        }
                        if let Some(fl_anchor) = free_look_anchor {
                            if !state.free_look_active
                                && any_matches_press(free_look_bindings, token, &self.pressed_tokens)
                            {
                                state.free_look_active = true;
                                state.recenter_at = None;
                                state.pan_settle_until = None;
                                state.pending_dx = 0.0;
                                state.pending_dy = 0.0;
                                state.pending_from_recenter = false;
                                state.recenter_dir = (0, 0);
                                state.ema_vel_pct_per_ms = 0.0;
                                state.cur_x = fl_anchor.x as f64;
                                state.cur_y = fl_anchor.y as f64;
                                let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                                self.pool.end(
                                    &SlotOwner::AimPan {
                                        control_idx: ctrl_idx,
                                    },
                                    sink,
                                )?;
                                self.pool.begin(
                                    SlotOwner::AimPan {
                                        control_idx: ctrl_idx,
                                    },
                                    gx,
                                    gy,
                                    sink,
                                )?;
                                state.pan_down = true;
                                state.last_pan_emit_at = None;
                                fired = true;
                            }
                        }
                        if any_matches_press(ads_bindings, token, &self.pressed_tokens) {
                            if *ads_hold_mode {
                                state.ads_active = true;
                            } else {
                                state.ads_active = !state.ads_active;
                            }
                            fired = true;
                        }
                    }
                }
                RuntimeControl::FreeLook {
                    anchor,
                    input_mode,
                    hold_bindings,
                    dir_bindings,
                    state,
                    ..
                } => {
                    if *input_mode == FreeLookInputMode::Mouse
                        && any_matches_press(hold_bindings, token, &self.pressed_tokens)
                    {
                        if !state.active {
                            state.active = true;
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            state.last_tick_at = Some(now);
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(
                                SlotOwner::FreeLook {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            overlay_changed = true;
                        }
                        fired = true;
                    } else if *input_mode == FreeLookInputMode::Keyboard {
                        for (didx, b) in dir_bindings.iter().enumerate() {
                            if any_matches_press(b, token, &self.pressed_tokens) {
                                state.dir_held[didx] = true;
                                fired = true;
                            }
                        }
                        if fired && !state.active {
                            state.active = true;
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            state.last_tick_at = Some(now);
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(
                                SlotOwner::FreeLook {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::Swipe {
                    start,
                    end,
                    speed,
                    bindings,
                    state,
                    ..
                } => {
                    if !exclusive_active && any_matches_press(bindings, token, &self.pressed_tokens) {
                        state.key_held = true;
                        let dist = ((end.x - start.x) as f64).hypot((end.y - start.y) as f64);
                        state.duration_ms = (dist / (*speed as f64).max(1.0) * 1000.0).max(16.0);
                        state.started_at = now;
                        state.last_tick_at = Some(now);
                        state.holding_end = false;
                        state.active = true;
                        state.cur_x = start.x as f64;
                        state.cur_y = start.y as f64;
                        let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                        self.pool.begin(
                            SlotOwner::Swipe {
                                control_idx: ctrl_idx,
                            },
                            gx,
                            gy,
                            sink,
                        )?;
                        fired = true;
                        overlay_changed = true;
                    }
                }
                RuntimeControl::Zoom {
                    center,
                    spread_a,
                    spread_b,
                    in_bindings,
                    out_bindings,
                    amplitude,
                    state,
                    ..
                } => {
                    let press_in = any_matches_press(in_bindings, token, &self.pressed_tokens);
                    let press_out = any_matches_press(out_bindings, token, &self.pressed_tokens);
                    if press_in || press_out {
                        if press_in {
                            state.in_held = true;
                        }
                        if press_out {
                            state.out_held = true;
                        }
                        state.idle_release_at = None;
                        let next_dir = (state.in_held as i32 - state.out_held as i32) as f64;
                        state.direction = next_dir;
                        if !state.active {
                            state.active = true;
                            state.progress = if next_dir >= 0.0 { 0.0 } else { 1.0 };
                            state.last_tick_at = Some(now);
                            begin_zoom_slots(
                                ctrl_idx,
                                *center,
                                *spread_a,
                                *spread_b,
                                *amplitude,
                                state.progress,
                                &vp,
                                &mut self.pool,
                                sink,
                            )?;
                            overlay_changed = true;
                        }
                        fired = true;
                    }
                }
                RuntimeControl::MobaDPad {
                    center,
                    hero_origin,
                    move_bindings,
                    hero_speed,
                    state,
                    ..
                } => {
                    if any_matches_press(move_bindings, token, &self.pressed_tokens) {
                        let vx = cursor.0 - hero_origin.x as f64;
                        let vy = cursor.1 - hero_origin.y as f64;
                        let dist = vx.hypot(vy);
                        let (nx, ny) = if dist > 1e-3 {
                            (vx / dist, vy / dist)
                        } else {
                            (0.0, 0.0)
                        };
                        state.key_held = true;
                        state.target_dx = nx;
                        state.target_dy = ny;
                        let travel_ms = (dist / (*hero_speed as f64).max(1.0) * 1000.0).max(60.0);
                        state.expire_at = Some(now + Duration::from_millis(travel_ms as u64));
                        state.last_tick_at = Some(now);
                        if !state.active {
                            state.active = true;
                            state.cur_x = center.x as f64;
                            state.cur_y = center.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(
                                SlotOwner::MobaDPad {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            overlay_changed = true;
                        }
                        fired = true;
                    }
                }
                RuntimeControl::MobaSkillPad {
                    anchor,
                    hero_origin,
                    radius,
                    deadzone_radius,
                    min_swipe_radius,
                    y_axis_ratio,
                    bindings,
                    autocast_toggle_bindings,
                    stop_movement_on_cast,
                    cast_mode,
                    cancel_enabled,
                    cancel_bindings,
                    cancel_grace_ms,
                    no_cancel_on_switch,
                    state,
                    ..
                } => {
                    if any_matches_press(autocast_toggle_bindings, token, &self.pressed_tokens) {
                        state.effective_mode = if state.effective_mode == MobaCastMode::Auto {
                            *cast_mode
                        } else {
                            MobaCastMode::Auto
                        };
                        fired = true;
                    } else if *cancel_enabled
                        && matches!(state.phase, SkillPhase::Aiming | SkillPhase::PreviewHold)
                        && any_matches_press(cancel_bindings, token, &self.pressed_tokens)
                    {
                        let grace_ok = state
                            .started_at
                            .is_none_or(|t| now >= t + Duration::from_millis(*cancel_grace_ms as u64));
                        if grace_ok {
                            state.phase = SkillPhase::Canceling;
                            state.phase_at = Some(now);
                            state.last_tick_at = Some(now);
                            state.cancel_start_x = state.cur_x;
                            state.cancel_start_y = state.cur_y;
                            fired = true;
                        }
                    } else if any_matches_press(bindings, token, &self.pressed_tokens) {
                        if *stop_movement_on_cast {
                            stop_moba_dpad = true;
                        }
                        if !*no_cancel_on_switch {
                            cancel_other_skills = Some(idx);
                        }
                        let owner = SlotOwner::MobaSkill {
                            control_idx: ctrl_idx,
                        };
                        state.cur_x = anchor.x as f64;
                        state.cur_y = anchor.y as f64;
                        let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                        self.pool.begin(owner, gx, gy, sink)?;
                        state.started_at = Some(now);
                        state.phase_at = Some(now);
                        state.last_tick_at = None;
                        if state.effective_mode == MobaCastMode::Auto {
                            state.phase = SkillPhase::AutoCasting;
                        } else {
                            state.phase = SkillPhase::Aiming;
                            let (ax, ay) = compute_skill_aim(
                                *anchor,
                                *hero_origin,
                                cursor,
                                *radius,
                                *deadzone_radius,
                                *min_swipe_radius,
                                *y_axis_ratio,
                            );
                            state.cur_x = ax;
                            state.cur_y = ay;
                            let (agx, agy) = vp.norm_to_guest_px(ax, ay);
                            self.pool.update(&owner, agx, agy, sink)?;
                        }
                        fired = true;
                        overlay_changed = true;
                    }
                }
                RuntimeControl::Rotate {
                    center,
                    radius,
                    starting_angle_deg,
                    cw_bindings,
                    ccw_bindings,
                    state,
                    ..
                } => {
                    let press_cw = any_matches_press(cw_bindings, token, &self.pressed_tokens);
                    let press_ccw = any_matches_press(ccw_bindings, token, &self.pressed_tokens);
                    if press_cw || press_ccw {
                        if press_cw {
                            state.cw_held = true;
                        }
                        if press_ccw {
                            state.ccw_held = true;
                        }
                        if !state.active {
                            state.active = true;
                            state.angle_deg = *starting_angle_deg as f64;
                            state.activated_at = Some(now);
                            state.last_tick_at = Some(now);
                            begin_rotate_slots(ctrl_idx, *center, *radius, state.angle_deg, &vp, &mut self.pool, sink)?;
                            overlay_changed = true;
                        }
                        fired = true;
                    }
                }
                RuntimeControl::Tilt {
                    dir_bindings,
                    state,
                    ..
                } => {
                    for (didx, b) in dir_bindings.iter().enumerate() {
                        if any_matches_press(b, token, &self.pressed_tokens) {
                            state.dir_held[didx] = true;
                            state.last_tick_at = Some(now);
                            fired = true;
                        }
                    }
                }
                RuntimeControl::Script {
                    bindings,
                    state,
                    ..
                } => {
                    if !exclusive_active && any_matches_press(bindings, token, &self.pressed_tokens) {
                        if !state.on_press_ops.is_empty() {
                            state.running = Some(ActiveScript {
                                stack: vec![ScriptFrame {
                                    ops: state.on_press_ops.clone(),
                                    ip: 0,
                                    remaining_loops: None,
                                    is_loop: false,
                                    iter_started_at: now,
                                }],
                                resume_at: None,
                                pending_tap_release: None,
                                active_swipe: None,
                                held_slots: HashSet::new(),
                                held_keys: HashSet::new(),
                                started_at: now,
                                iterations_executed: 0,
                                steps_executed: 0,
                            });
                            started_script = true;
                        }
                        fired = true;
                        overlay_changed = true;
                    }
                }
                RuntimeControl::GamepadBinding {
                    anchor,
                    token: gp_tok,
                    controller_slot,
                    mode,
                    active,
                    ..
                } => {
                    let expected_slot_tok = if *controller_slot == 0 {
                        gp_tok.clone()
                    } else {
                        gp_tok.replace("gamepad:", &format!("gamepad{controller_slot}:"))
                    };
                    if token == expected_slot_tok || (*controller_slot == 0 && token == gp_tok.as_str()) {
                        if matches!(mode, GamepadBindingMode::Tap | GamepadBindingMode::Hold) && !*active {
                            *active = true;
                            let (gx, gy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                            self.pool.begin(
                                SlotOwner::Gamepad {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            overlay_changed = true;
                        }
                        fired = true;
                    }
                }
                RuntimeControl::EdgeScroll { .. } | RuntimeControl::Scroll { .. } => {}
            }
            if fired {
                consumed = true;
                if meta.exclusive_enabled {
                    new_exclusive = Some(now + Duration::from_millis(meta.exclusive_delay_ms as u64));
                }
            }
        }

        if stop_moba_dpad {
            for (idx, meta) in self.controls.iter_mut().enumerate() {
                if let RuntimeControl::MobaDPad { state, .. } = &mut meta.runtime {
                    if state.active {
                        self.pool.end(
                            &SlotOwner::MobaDPad {
                                control_idx: idx as u16,
                            },
                            sink,
                        )?;
                        state.active = false;
                        state.expire_at = None;
                    }
                }
            }
        }
        if let Some(active_idx) = cancel_other_skills {
            for (idx, meta) in self.controls.iter_mut().enumerate() {
                if let RuntimeControl::MobaSkillPad {
                    cancel_anchor,
                    cancel_enabled,
                    state,
                    ..
                } = &mut meta.runtime
                {
                    if idx != active_idx
                        && *cancel_enabled
                        && matches!(state.phase, SkillPhase::Aiming | SkillPhase::PreviewHold)
                    {
                        if cancel_anchor.is_some() {
                            state.phase = SkillPhase::Canceling;
                            state.phase_at = Some(now);
                            state.last_tick_at = Some(now);
                            state.cancel_start_x = state.cur_x;
                            state.cancel_start_y = state.cur_y;
                        } else {
                            self.pool.end(
                                &SlotOwner::MobaSkill {
                                    control_idx: idx as u16,
                                },
                                sink,
                            )?;
                            state.phase = SkillPhase::Idle;
                            state.last_tick_at = None;
                        }
                    }
                }
            }
        }
        if cleared_script_aim {
            self.script_aim_suspended = false;
            self.script_aim_resume_rect = None;
            self.script_aim_resume_at = None;
        }
        if let Some(until) = new_exclusive {
            self.exclusive_until = Some(until);
        }
        if overlay_changed {
            self.refresh_aim_lock_cache();
            self.overlay_dirty = true;
        }
        if started_script {
            self.tick(now, sink)?;
        }
        Ok(consumed)
    }

    fn dispatch_token_up(
        &mut self,
        token: &str,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<bool, InputError> {
        let mut consumed = false;
        let mut overlay_changed = false;
        let aim_locked_now = self.is_pointer_locked();
        let vp = self.viewport;

        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            match &mut meta.runtime {
                RuntimeControl::Tap {
                    bindings,
                    active,
                    ..
                } => {
                    if *active && any_involves(bindings, token) && !any_held(bindings, &self.pressed_tokens) {
                        *active = false;
                        self.pool.end(
                            &SlotOwner::Tap {
                                control_idx: ctrl_idx,
                            },
                            sink,
                        )?;
                        consumed = true;
                        if !aim_locked_now {
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::RepeatedTap {
                    bindings,
                    state,
                    ..
                } => {
                    if any_involves(bindings, token) && !any_held(bindings, &self.pressed_tokens) {
                        state.key_held = false;
                        consumed = true;
                    }
                }
                RuntimeControl::DPad {
                    dir_bindings,
                    speed_modifiers,
                    state,
                    ..
                } => {
                    let mut touched = false;
                    for (didx, b) in dir_bindings.iter().enumerate() {
                        if any_involves(b, token) {
                            state.dir_held[didx] = any_held(b, &self.pressed_tokens);
                            touched = true;
                        }
                    }
                    for (midx, (b, _)) in speed_modifiers.iter().enumerate() {
                        if any_involves(b, token) {
                            state.mod_held[midx] = any_held(b, &self.pressed_tokens);
                            state.moving = true;
                            touched = true;
                        }
                    }
                    if touched {
                        consumed = true;
                        if state.touch_active && !has_dpad_input(state) {
                            self.pool.end(
                                &SlotOwner::DPad {
                                    control_idx: ctrl_idx,
                                },
                                sink,
                            )?;
                            state.touch_active = false;
                            state.moving = false;
                            state.activated_at = None;
                            state.last_input_at = None;
                            if !aim_locked_now {
                                overlay_changed = true;
                            }
                        }
                    }
                }
                RuntimeControl::AimPanShoot {
                    anchor,
                    suspend_bindings,
                    fire_bindings,
                    free_look_bindings,
                    ads_bindings,
                    ads_hold_mode,
                    state,
                    ..
                } => {
                    if state.suspended
                        && any_involves(suspend_bindings, token)
                        && !any_held(suspend_bindings, &self.pressed_tokens)
                    {
                        state.suspended = false;
                        state.recenter_at = None;
                        state.pan_settle_until = None;
                        state.pending_dx = 0.0;
                        state.pending_dy = 0.0;
                        state.pending_from_recenter = false;
                        state.recenter_dir = (0, 0);
                        state.ema_vel_pct_per_ms = 0.0;
                        if state.locked {
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(
                                SlotOwner::AimPan {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            state.pan_down = true;
                            state.last_pan_emit_at = None;
                        }
                        consumed = true;
                        overlay_changed = true;
                    }
                    if state.fire_active
                        && any_involves(fire_bindings, token)
                        && !any_held(fire_bindings, &self.pressed_tokens)
                    {
                        state.fire_active = false;
                        self.pool.end(
                            &SlotOwner::AimFire {
                                control_idx: ctrl_idx,
                            },
                            sink,
                        )?;
                        consumed = true;
                    }
                    if state.free_look_active
                        && any_involves(free_look_bindings, token)
                        && !any_held(free_look_bindings, &self.pressed_tokens)
                    {
                        state.free_look_active = false;
                        state.recenter_at = None;
                        state.pan_settle_until = None;
                        state.pending_dx = 0.0;
                        state.pending_dy = 0.0;
                        state.pending_from_recenter = false;
                        state.recenter_dir = (0, 0);
                        state.ema_vel_pct_per_ms = 0.0;
                        if state.locked && !state.suspended {
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.end(
                                &SlotOwner::AimPan {
                                    control_idx: ctrl_idx,
                                },
                                sink,
                            )?;
                            self.pool.begin(
                                SlotOwner::AimPan {
                                    control_idx: ctrl_idx,
                                },
                                gx,
                                gy,
                                sink,
                            )?;
                            state.pan_down = true;
                            state.last_pan_emit_at = None;
                        }
                        consumed = true;
                    }
                    if *ads_hold_mode
                        && state.ads_active
                        && any_involves(ads_bindings, token)
                        && !any_held(ads_bindings, &self.pressed_tokens)
                    {
                        state.ads_active = false;
                        consumed = true;
                    }
                }
                RuntimeControl::FreeLook {
                    input_mode,
                    hold_bindings,
                    dir_bindings,
                    state,
                    ..
                } => {
                    if *input_mode == FreeLookInputMode::Mouse
                        && state.active
                        && any_involves(hold_bindings, token)
                        && !any_held(hold_bindings, &self.pressed_tokens)
                    {
                        self.pool.end(
                            &SlotOwner::FreeLook {
                                control_idx: ctrl_idx,
                            },
                            sink,
                        )?;
                        state.active = false;
                        state.recenter_at = None;
                        consumed = true;
                        overlay_changed = true;
                    } else if *input_mode == FreeLookInputMode::Keyboard {
                        let mut touched = false;
                        for (didx, b) in dir_bindings.iter().enumerate() {
                            if any_involves(b, token) {
                                state.dir_held[didx] = any_held(b, &self.pressed_tokens);
                                touched = true;
                            }
                        }
                        if touched {
                            consumed = true;
                            if state.active && !state.dir_held.iter().any(|&h| h) {
                                self.pool.end(
                                    &SlotOwner::FreeLook {
                                        control_idx: ctrl_idx,
                                    },
                                    sink,
                                )?;
                                state.active = false;
                                state.recenter_at = None;
                                overlay_changed = true;
                            }
                        }
                    }
                }
                RuntimeControl::Swipe {
                    cancel_on_release,
                    bindings,
                    state,
                    ..
                } => {
                    if any_involves(bindings, token) && !any_held(bindings, &self.pressed_tokens) {
                        state.key_held = false;
                        if state.active && (state.holding_end || *cancel_on_release) {
                            self.pool.end(
                                &SlotOwner::Swipe {
                                    control_idx: ctrl_idx,
                                },
                                sink,
                            )?;
                            state.active = false;
                            state.holding_end = false;
                            state.last_tick_at = None;
                            overlay_changed = true;
                        }
                        consumed = true;
                    }
                }
                RuntimeControl::Zoom {
                    in_bindings,
                    out_bindings,
                    state,
                    ..
                } => {
                    let mut touched = false;
                    if any_involves(in_bindings, token) {
                        state.in_held = any_held(in_bindings, &self.pressed_tokens);
                        touched = true;
                    }
                    if any_involves(out_bindings, token) {
                        state.out_held = any_held(out_bindings, &self.pressed_tokens);
                        touched = true;
                    }
                    if touched {
                        consumed = true;
                        state.direction = (state.in_held as i32 - state.out_held as i32) as f64;
                        if state.active && state.direction == 0.0 {
                            release_zoom_slots(ctrl_idx, &mut self.pool, sink)?;
                            state.active = false;
                            state.idle_release_at = None;
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::MobaDPad {
                    move_bindings,
                    state,
                    ..
                } => {
                    if any_involves(move_bindings, token)
                        && !any_held(move_bindings, &self.pressed_tokens)
                    {
                        state.key_held = false;
                        consumed = true;
                        if state.active && state.expire_at.is_none() {
                            self.pool.end(
                                &SlotOwner::MobaDPad {
                                    control_idx: ctrl_idx,
                                },
                                sink,
                            )?;
                            state.active = false;
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::MobaSkillPad {
                    bindings,
                    min_skill_time_ms,
                    state,
                    ..
                } => {
                    if any_involves(bindings, token) && !any_held(bindings, &self.pressed_tokens) {
                        consumed = true;
                        if state.phase == SkillPhase::Aiming {
                            match state.effective_mode {
                                MobaCastMode::Quick => {
                                    let min_dur = Duration::from_millis(*min_skill_time_ms as u64);
                                    let elapsed = state
                                        .started_at
                                        .map(|t| now.saturating_duration_since(t))
                                        .unwrap_or(min_dur);
                                    if elapsed < min_dur {
                                        state.phase = SkillPhase::AutoCasting;
                                        state.phase_at = Some(now);
                                    } else {
                                        self.pool.end(
                                            &SlotOwner::MobaSkill {
                                                control_idx: ctrl_idx,
                                            },
                                            sink,
                                        )?;
                                        state.phase = SkillPhase::Idle;
                                        state.last_tick_at = None;
                                        overlay_changed = true;
                                    }
                                }
                                MobaCastMode::Manual => {
                                    state.phase = SkillPhase::PreviewHold;
                                }
                                MobaCastMode::Auto => {}
                            }
                        }
                    }
                }
                RuntimeControl::Rotate {
                    cw_bindings,
                    ccw_bindings,
                    state,
                    ..
                } => {
                    let mut touched = false;
                    if any_involves(cw_bindings, token) {
                        state.cw_held = any_held(cw_bindings, &self.pressed_tokens);
                        touched = true;
                    }
                    if any_involves(ccw_bindings, token) {
                        state.ccw_held = any_held(ccw_bindings, &self.pressed_tokens);
                        touched = true;
                    }
                    if touched {
                        consumed = true;
                        if state.active && !state.cw_held && !state.ccw_held {
                            release_rotate_slots(ctrl_idx, &mut self.pool, sink)?;
                            state.active = false;
                            overlay_changed = true;
                        }
                    }
                }
                RuntimeControl::Tilt {
                    dir_bindings,
                    state,
                    ..
                } => {
                    let mut touched = false;
                    for (didx, b) in dir_bindings.iter().enumerate() {
                        if any_involves(b, token) {
                            state.dir_held[didx] = any_held(b, &self.pressed_tokens);
                            state.last_tick_at = Some(now);
                            touched = true;
                        }
                    }
                    if touched {
                        consumed = true;
                    }
                }
                RuntimeControl::Script {
                    bindings,
                    state,
                    ..
                } => {
                    if any_involves(bindings, token) && !any_held(bindings, &self.pressed_tokens) {
                        if !state.on_release_ops.is_empty() {
                            state.running = Some(ActiveScript {
                                stack: vec![ScriptFrame {
                                    ops: state.on_release_ops.clone(),
                                    ip: 0,
                                    remaining_loops: None,
                                    is_loop: false,
                                    iter_started_at: now,
                                }],
                                resume_at: None,
                                pending_tap_release: None,
                                active_swipe: None,
                                held_slots: HashSet::new(),
                                held_keys: HashSet::new(),
                                started_at: now,
                                iterations_executed: 0,
                                steps_executed: 0,
                            });
                        }
                        consumed = true;
                    }
                }
                RuntimeControl::GamepadBinding {
                    token: gp_tok,
                    controller_slot,
                    active,
                    ..
                } => {
                    let expected = if *controller_slot == 0 {
                        gp_tok.clone()
                    } else {
                        gp_tok.replace("gamepad:", &format!("gamepad{controller_slot}:"))
                    };
                    if *active && (token == expected || (*controller_slot == 0 && token == gp_tok.as_str())) {
                        *active = false;
                        self.pool.end(
                            &SlotOwner::Gamepad {
                                control_idx: ctrl_idx,
                            },
                            sink,
                        )?;
                        consumed = true;
                        overlay_changed = true;
                    }
                }
                RuntimeControl::EdgeScroll { .. } | RuntimeControl::Scroll { .. } => {}
            }
        }
        if overlay_changed {
            self.refresh_aim_lock_cache();
            self.overlay_dirty = true;
        }
        Ok(consumed)
    }

    fn handle_mouse_rel(
        &mut self,
        dx: f64,
        dy: f64,
        pre_paced: bool,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let vp = self.viewport;
        let pan_interval = self.pan_step_interval;
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            match &mut meta.runtime {
                RuntimeControl::AimPanShoot {
                    anchor,
                    sensitivity_x,
                    sensitivity_ratio_y,
                    mouse_acceleration,
                    edge_margin_pct,
                    recenter_delay_ms,
                    free_look_anchor,
                    ads_multiplier,
                    state,
                    ..
                } if state.locked && !state.suspended => {
                    if !dx.is_finite() || !dy.is_finite() {
                        continue;
                    }
                    let mag = dx.hypot(dy);
                    let scale = if mag > AIM_MAX_RAW_MAG {
                        AIM_MAX_RAW_MAG / mag
                    } else {
                        1.0
                    };
                    let cdx = dx * scale;
                    let cdy = dy * scale;
                    let accel = if *mouse_acceleration {
                        let dt = state
                            .last_move_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(0.008)
                            .max(0.001);
                        let speed = cdx.hypot(cdy) / dt;
                        (1.0 + (speed / 2400.0).min(MOUSE_ACCEL_MAX_MULT - 1.0)).max(1.0)
                    } else {
                        1.0
                    };
                    let prev_move_at = state.last_move_at;
                    state.last_move_at = Some(now);
                    let ads_mul = if state.ads_active {
                        *ads_multiplier as f64
                    } else {
                        1.0
                    };
                    let aspect = (vp.guest_width as f64 / vp.guest_height.max(1) as f64).clamp(0.4, 3.0);
                    let sx = cdx * *sensitivity_x as f64 * ads_mul * accel * 0.15;
                    let sy = cdy
                        * *sensitivity_x as f64
                        * *sensitivity_ratio_y as f64
                        * aspect
                        * ads_mul
                        * accel
                        * 0.15;
                    let active_anchor = if state.free_look_active {
                        free_look_anchor.unwrap_or(*anchor)
                    } else {
                        *anchor
                    };
                    apply_pan_delta(
                        ctrl_idx,
                        active_anchor,
                        sx,
                        sy,
                        *edge_margin_pct as f64,
                        *recenter_delay_ms,
                        pan_interval,
                        pre_paced,
                        prev_move_at,
                        now,
                        &vp,
                        state,
                        &mut self.pool,
                        sink,
                    )?;
                }
                RuntimeControl::FreeLook {
                    anchor,
                    input_mode: FreeLookInputMode::Mouse,
                    sensitivity,
                    mouse_acceleration,
                    edge_reset_ms,
                    state,
                    ..
                } if state.active => {
                    let owner = SlotOwner::FreeLook {
                        control_idx: ctrl_idx,
                    };
                    if !dx.is_finite() || !dy.is_finite() {
                        continue;
                    }
                    let mag = dx.hypot(dy);
                    let scale = if mag > AIM_MAX_RAW_MAG {
                        AIM_MAX_RAW_MAG / mag
                    } else {
                        1.0
                    };
                    let cdx = dx * scale;
                    let cdy = dy * scale;
                    let accel = if *mouse_acceleration {
                        let dt = state
                            .last_move_at
                            .map(|t| now.saturating_duration_since(t).as_secs_f64())
                            .unwrap_or(0.008)
                            .max(0.001);
                        (1.0 + (cdx.hypot(cdy) / dt / 2400.0).min(1.8)).max(1.0)
                    } else {
                        1.0
                    };
                    state.last_move_at = Some(now);
                    let aspect = (vp.guest_width as f64 / vp.guest_height.max(1) as f64).clamp(0.4, 3.0);
                    let nx = state.cur_x + cdx * *sensitivity as f64 * accel * 0.15;
                    let ny = state.cur_y + cdy * *sensitivity as f64 * aspect * accel * 0.15;
                    if !(2.0..=98.0).contains(&nx) || !(2.0..=98.0).contains(&ny) {
                        state.last_pan_slot = self.pool.slot_of(&owner);
                        self.pool.end(&owner, sink)?;
                        if *edge_reset_ms == 0 {
                            state.cur_x = anchor.x as f64;
                            state.cur_y = anchor.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool
                                .begin_excluding_slot(owner, gx, gy, state.last_pan_slot, sink)?;
                        } else {
                            state.recenter_at = Some(now + Duration::from_millis(*edge_reset_ms as u64));
                        }
                    } else {
                        state.cur_x = nx;
                        state.cur_y = ny;
                        let (gx, gy) = vp.norm_to_guest_px(nx, ny);
                        self.pool.update(&owner, gx, gy, sink)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn handle_scroll(
        &mut self,
        dx: f64,
        dy: f64,
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let vp = self.viewport;
        let mut wheel_consumed = false;

        // First offer scroll events to Zoom primitives matching their modifier.
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            if let RuntimeControl::Zoom {
                center,
                spread_a,
                spread_b,
                wheel_modifier,
                speed,
                amplitude,
                consume_wheel,
                state,
                ..
            } = &mut meta.runtime
            {
                let mod_ok = wheel_modifier.is_empty() || any_held(wheel_modifier, &self.pressed_tokens);
                if mod_ok && dy.abs() > f64::EPSILON {
                    let step = (dy.signum() * 0.18 * *speed as f64).clamp(-0.5, 0.5);
                    if !state.active {
                        state.active = true;
                        state.progress = 0.5;
                        begin_zoom_slots(
                            ctrl_idx,
                            *center,
                            *spread_a,
                            *spread_b,
                            *amplitude,
                            state.progress,
                            &vp,
                            &mut self.pool,
                            sink,
                        )?;
                    }
                    state.progress = (state.progress + step).clamp(0.0, 1.0);
                    state.idle_release_at = Some(now + Duration::from_millis(ZOOM_WHEEL_IDLE_MS));
                    update_zoom_slots(
                        ctrl_idx,
                        *center,
                        *spread_a,
                        *spread_b,
                        *amplitude,
                        state.progress,
                        &vp,
                        &mut self.pool,
                        sink,
                    )?;
                    if *consume_wheel {
                        wheel_consumed = true;
                    }
                }
            }
        }
        if wheel_consumed {
            return Ok(());
        }

        // Otherwise drive Scroll primitives.
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            if let RuntimeControl::Scroll {
                anchor,
                speed,
                amplitude,
                consume_wheel,
                state,
                ..
            } = &mut meta.runtime
            {
                if dx.abs() <= f64::EPSILON && dy.abs() <= f64::EPSILON {
                    continue;
                }
                let amp = *amplitude as f64;
                let end_x = (anchor.x as f64 - dx.signum() * if dx.abs() > 0.0 { amp } else { 0.0 }).clamp(0.0, 100.0);
                let end_y = (anchor.y as f64 + dy.signum() * if dy.abs() > 0.0 { amp } else { 0.0 }).clamp(0.0, 100.0);
                let dist = (end_x - anchor.x as f64).hypot(end_y - anchor.y as f64);
                state.start_x = anchor.x as f64;
                state.start_y = anchor.y as f64;
                state.end_x = end_x;
                state.end_y = end_y;
                state.started_at = now;
                state.last_tick_at = Some(now);
                state.duration_ms = (dist / (*speed as f64).max(10.0) * 1000.0).max(24.0);
                state.active = true;
                let (gx, gy) = vp.norm_to_guest_px(state.start_x, state.start_y);
                self.pool.begin(
                    SlotOwner::Scroll {
                        control_idx: idx as u16,
                    },
                    gx,
                    gy,
                    sink,
                )?;
                if *consume_wheel {
                    break;
                }
            }
        }
        Ok(())
    }

    fn update_cursor_dependent_controls(
        &mut self,
        cursor: (f64, f64),
        now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        let vp = self.viewport;
        let aim_locked = self.is_pointer_locked();

        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            match &mut meta.runtime {
                RuntimeControl::MobaDPad {
                    hero_origin,
                    state,
                    ..
                } if state.active && state.key_held => {
                    let vx = cursor.0 - hero_origin.x as f64;
                    let vy = cursor.1 - hero_origin.y as f64;
                    let d = vx.hypot(vy);
                    if d > 1e-3 {
                        state.target_dx = vx / d;
                        state.target_dy = vy / d;
                    }
                }
                RuntimeControl::MobaSkillPad {
                    anchor,
                    hero_origin,
                    radius,
                    deadzone_radius,
                    min_swipe_radius,
                    y_axis_ratio,
                    state,
                    ..
                } if matches!(state.phase, SkillPhase::Aiming | SkillPhase::PreviewHold) => {
                    let (ax, ay) = compute_skill_aim(
                        *anchor,
                        *hero_origin,
                        cursor,
                        *radius,
                        *deadzone_radius,
                        *min_swipe_radius,
                        *y_axis_ratio,
                    );
                    state.cur_x = ax;
                    state.cur_y = ay;
                    let (gx, gy) = vp.norm_to_guest_px(ax, ay);
                    self.pool.update(
                        &SlotOwner::MobaSkill {
                            control_idx: ctrl_idx,
                        },
                        gx,
                        gy,
                        sink,
                    )?;
                }
                RuntimeControl::EdgeScroll {
                    center,
                    enabled,
                    margin_x_pct,
                    margin_y_pct,
                    state,
                    ..
                } if *enabled && !aim_locked => {
                    let mx = *margin_x_pct as f64;
                    let my = *margin_y_pct as f64;
                    let dir_x = if cursor.0 <= mx {
                        1.0
                    } else if cursor.0 >= 100.0 - mx {
                        -1.0
                    } else {
                        0.0
                    };
                    let dir_y = if cursor.1 <= my {
                        1.0
                    } else if cursor.1 >= 100.0 - my {
                        -1.0
                    } else {
                        0.0
                    };
                    let owner = SlotOwner::EdgeScroll {
                        control_idx: ctrl_idx,
                    };
                    if dir_x != 0.0 || dir_y != 0.0 {
                        state.dir_x = dir_x;
                        state.dir_y = dir_y;
                        if !state.active {
                            state.active = true;
                            state.hover_started_at = Some(now);
                            state.last_tick_at = Some(now);
                            state.cur_x = center.x as f64;
                            state.cur_y = center.y as f64;
                            let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                            self.pool.begin(owner, gx, gy, sink)?;
                        }
                    } else if state.active {
                        self.pool.end(&owner, sink)?;
                        state.active = false;
                        state.hover_started_at = None;
                        state.recenter_at = None;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn confirm_manual_moba_skills(&mut self, sink: &mut dyn InputSink) -> Result<(), InputError> {
        let mut changed = false;
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            if let RuntimeControl::MobaSkillPad { state, .. } = &mut meta.runtime {
                if state.phase == SkillPhase::PreviewHold {
                    self.pool.end(
                        &SlotOwner::MobaSkill {
                            control_idx: idx as u16,
                        },
                        sink,
                    )?;
                    state.phase = SkillPhase::Idle;
                    state.last_tick_at = None;
                    changed = true;
                }
            }
        }
        if changed {
            self.overlay_dirty = true;
        }
        Ok(())
    }

    fn toggle_aim_lock(&mut self, now: Instant, sink: &mut dyn InputSink) -> Result<(), InputError> {
        let target = !self.is_pointer_locked();
        self.set_aim_lock(target, now, sink)
    }

    fn set_aim_lock(
        &mut self,
        locked: bool,
        _now: Instant,
        sink: &mut dyn InputSink,
    ) -> Result<(), InputError> {
        self.script_aim_suspended = false;
        self.script_aim_resume_rect = None;
        self.script_aim_resume_at = None;
        if locked && self.direct_pointer_down {
            self.direct_pointer_down = false;
            self.direct_pointer_down_norm = None;
            self.direct_pointer_last_emit_at = None;
            self.direct_pointer_pending_norm = None;
            self.pool.end(&SlotOwner::DirectPointer, sink)?;
        }
        let vp = self.viewport;
        for (idx, meta) in self.controls.iter_mut().enumerate() {
            let ctrl_idx = idx as u16;
            if let RuntimeControl::AimPanShoot {
                anchor, state, ..
            } = &mut meta.runtime
            {
                if state.locked == locked {
                    continue;
                }
                state.locked = locked;
                state.suspended = false;
                state.recenter_at = None;
                state.pan_settle_until = None;
                state.pending_dx = 0.0;
                state.pending_dy = 0.0;
                state.pending_from_recenter = false;
                state.recenter_dir = (0, 0);
                state.ema_vel_pct_per_ms = 0.0;
                let owner = SlotOwner::AimPan {
                    control_idx: ctrl_idx,
                };
                if locked {
                    state.cur_x = anchor.x as f64;
                    state.cur_y = anchor.y as f64;
                    let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
                    self.pool.begin(owner, gx, gy, sink)?;
                    state.pan_down = true;
                    state.last_pan_emit_at = None;
                } else {
                    self.pool.end(&owner, sink)?;
                    state.pan_down = false;
                    state.last_pan_emit_at = None;
                    if state.fire_active {
                        state.fire_active = false;
                        self.pool.end(
                            &SlotOwner::AimFire {
                                control_idx: ctrl_idx,
                            },
                            sink,
                        )?;
                    }
                }
                self.overlay_dirty = true;
            }
        }
        self.refresh_aim_lock_cache();
        Ok(())
    }

    fn rebuild_runtime_controls(&mut self) {
        self.script_aim_suspended = false;
        self.script_aim_resume_rect = None;
        self.script_aim_resume_at = None;
        self.controls.clear();
        self.aim_locked_cached = false;
        self.aim_suspended_cached = false;
        let Some(scheme) = self.scheme_file.active_scheme() else {
            return;
        };
        let fallback_hero_origin = scheme
            .controls
            .iter()
            .find_map(|item| match &item.kind {
                ControlKind::MobaDPad { hero_origin, .. } => Some(*hero_origin),
                _ => None,
            })
            .unwrap_or(Point2D::new(50.0, 55.0));

        for item in &scheme.controls {
            let runtime = build_runtime_control(item, fallback_hero_origin);
            self.controls.push(ControlMeta {
                item: item.clone(),
                exclusive_enabled: item.exclusive.enabled,
                exclusive_delay_ms: item.exclusive.delay_ms,
                runtime,
            });
        }
    }
}

fn build_runtime_control(item: &ControlItem, fallback_hero_origin: Point2D) -> RuntimeControl {
    match &item.kind {
        ControlKind::Tap { anchor, keys } => RuntimeControl::Tap {
            anchor: *anchor,
            bindings: compile_bindings(keys),
            active: false,
        },
        ControlKind::RepeatedTap {
            anchor,
            keys,
            count,
            delay_ms,
            repeat_until_release,
        } => RuntimeControl::RepeatedTap {
            anchor: *anchor,
            bindings: compile_bindings(keys),
            count: *count,
            delay_ms: *delay_ms,
            repeat_until_release: *repeat_until_release,
            state: RepeatState {
                active: false,
                key_held: false,
                finger_down: false,
                completed: 0,
                next_at: Instant::now(),
            },
        },
        ControlKind::DPad {
            center,
            radius,
            speed,
            activation_delay_ms,
            activation_speed,
            deadzone_radius,
            expiry_time_ms,
            keys,
            gamepad_stick,
            speed_modifiers,
            ..
        } => {
            let mods: Vec<(Vec<ComboBinding>, f32)> = speed_modifiers
                .iter()
                .map(|m| (compile_bindings(&m.keys), m.radius))
                .collect();
            let mod_held = vec![false; mods.len()];
            RuntimeControl::DPad {
                center: *center,
                radius: *radius,
                speed: *speed,
                activation_delay_ms: *activation_delay_ms,
                activation_speed: *activation_speed,
                deadzone_radius: *deadzone_radius,
                expiry_time_ms: *expiry_time_ms,
                dir_bindings: compile_dir_bindings(keys),
                gamepad_stick: *gamepad_stick,
                speed_modifiers: mods,
                state: DPadState {
                    dir_held: [false; 4],
                    mod_held,
                    analog_vec: (0.0, 0.0),
                    touch_active: false,
                    cur_x: center.x as f64,
                    cur_y: center.y as f64,
                    activated_at: None,
                    last_input_at: None,
                    last_tick_at: None,
                    moving: false,
                },
            }
        }
        ControlKind::AimPanShoot {
            anchor,
            toggle_keys,
            suspend_keys,
            sensitivity_x,
            sensitivity_ratio_y,
            mouse_acceleration,
            recenter,
            fire,
            free_look,
            ads_modifier,
            gamepad_stick,
            gamepad_sensitivity,
            ..
        } => {
            let (fire_anchor, fire_bindings) = match fire {
                Some(f) if f.enabled => (f.anchor, compile_bindings(&f.keys)),
                _ => (None, Vec::new()),
            };
            let (fl_anchor, fl_bindings) = match free_look {
                Some(fl) if fl.enabled => (fl.anchor, compile_bindings(&fl.keys)),
                _ => (None, Vec::new()),
            };
            let (ads_bindings, ads_mul, ads_hold) = match ads_modifier {
                Some(a) => (compile_bindings(&a.keys), a.sensitivity_multiplier, a.hold_mode),
                None => (Vec::new(), 1.0, true),
            };
            RuntimeControl::AimPanShoot {
                anchor: *anchor,
                toggle_bindings: compile_bindings(toggle_keys),
                suspend_bindings: compile_bindings(suspend_keys),
                sensitivity_x: *sensitivity_x,
                sensitivity_ratio_y: *sensitivity_ratio_y,
                mouse_acceleration: *mouse_acceleration,
                edge_margin_pct: recenter.edge_margin_pct,
                recenter_delay_ms: recenter.delay_ms,
                fire_anchor,
                fire_bindings,
                free_look_anchor: fl_anchor,
                free_look_bindings: fl_bindings,
                ads_bindings,
                ads_multiplier: ads_mul,
                ads_hold_mode: ads_hold,
                gamepad_stick: *gamepad_stick,
                gamepad_sensitivity: *gamepad_sensitivity,
                state: AimState {
                    locked: false,
                    suspended: false,
                    ads_active: false,
                    free_look_active: false,
                    fire_active: false,
                    pan_down: false,
                    last_pan_slot: None,
                    cur_x: anchor.x as f64,
                    cur_y: anchor.y as f64,
                    recenter_at: None,
                    pan_settle_until: None,
                    pending_dx: 0.0,
                    pending_dy: 0.0,
                    pending_from_recenter: false,
                    recenter_dir: (0, 0),
                    ema_vel_pct_per_ms: 0.0,
                    last_pan_emit_at: None,
                    last_move_at: None,
                    last_tick_at: None,
                    stick_vec: (0.0, 0.0),
                },
            }
        }
        ControlKind::FreeLook {
            anchor,
            input_mode,
            hold_keys,
            keys,
            sensitivity,
            speed,
            mouse_acceleration,
            edge_reset_ms,
        } => RuntimeControl::FreeLook {
            anchor: *anchor,
            input_mode: *input_mode,
            hold_bindings: compile_bindings(hold_keys),
            dir_bindings: compile_dir_bindings(keys),
            sensitivity: *sensitivity,
            speed: *speed,
            mouse_acceleration: *mouse_acceleration,
            edge_reset_ms: *edge_reset_ms,
            state: FreeLookState {
                active: false,
                last_pan_slot: None,
                dir_held: [false; 4],
                cur_x: anchor.x as f64,
                cur_y: anchor.y as f64,
                recenter_at: None,
                last_move_at: None,
                last_tick_at: None,
            },
        },
        ControlKind::Swipe {
            start,
            end,
            speed,
            hold,
            cancel_on_release,
            keys,
        } => RuntimeControl::Swipe {
            start: *start,
            end: *end,
            speed: *speed,
            hold: *hold,
            cancel_on_release: *cancel_on_release,
            bindings: compile_bindings(keys),
            state: SwipeState {
                active: false,
                key_held: false,
                started_at: Instant::now(),
                last_tick_at: None,
                duration_ms: 100.0,
                holding_end: false,
                cur_x: start.x as f64,
                cur_y: start.y as f64,
            },
        },
        ControlKind::Zoom {
            center,
            spread_a,
            spread_b,
            keys_in,
            keys_out,
            wheel_modifier,
            speed,
            amplitude,
            acceleration,
            consume_wheel,
        } => RuntimeControl::Zoom {
            center: *center,
            spread_a: *spread_a,
            spread_b: *spread_b,
            in_bindings: compile_bindings(keys_in),
            out_bindings: compile_bindings(keys_out),
            wheel_modifier: compile_bindings(wheel_modifier),
            speed: *speed,
            amplitude: *amplitude,
            acceleration: *acceleration,
            consume_wheel: *consume_wheel,
            state: ZoomState {
                active: false,
                in_held: false,
                out_held: false,
                progress: 0.5,
                direction: 0.0,
                idle_release_at: None,
                last_tick_at: None,
            },
        },
        ControlKind::MobaDPad {
            center,
            radius,
            hero_origin,
            move_keys,
            dpad_speed,
            hero_speed,
        } => RuntimeControl::MobaDPad {
            center: *center,
            radius: *radius,
            hero_origin: *hero_origin,
            move_bindings: compile_bindings(move_keys),
            dpad_speed: *dpad_speed,
            hero_speed: *hero_speed,
            state: MobaDPadState {
                active: false,
                key_held: false,
                cur_x: center.x as f64,
                cur_y: center.y as f64,
                target_dx: 0.0,
                target_dy: 0.0,
                expire_at: None,
                last_tick_at: None,
            },
        },
        ControlKind::MobaSkillPad {
            anchor,
            hero_origin,
            radius,
            deadzone_radius,
            y_axis_ratio,
            cast_mode,
            keys,
            autocast_toggle_keys,
            stop_movement_on_cast,
            min_skill_time_ms,
            min_skill_hold_time_ms,
            min_swipe_radius,
            cancel,
            ..
        } => {
            let (c_en, c_anc, c_keys, c_spd, c_nc, c_grace) = match cancel {
                Some(c) => (
                    c.enabled,
                    c.anchor,
                    compile_bindings(&c.keys),
                    c.speed,
                    c.no_cancel_on_switch,
                    c.grace_ms,
                ),
                None => (false, None, Vec::new(), 300.0, false, 150),
            };
            RuntimeControl::MobaSkillPad {
                anchor: *anchor,
                hero_origin: hero_origin.unwrap_or(fallback_hero_origin),
                radius: *radius,
                deadzone_radius: *deadzone_radius,
                y_axis_ratio: *y_axis_ratio,
                cast_mode: *cast_mode,
                bindings: compile_bindings(keys),
                autocast_toggle_bindings: compile_bindings(autocast_toggle_keys),
                stop_movement_on_cast: *stop_movement_on_cast,
                min_skill_time_ms: *min_skill_time_ms,
                min_skill_hold_time_ms: *min_skill_hold_time_ms,
                min_swipe_radius: *min_swipe_radius,
                cancel_enabled: c_en,
                cancel_anchor: c_anc,
                cancel_bindings: c_keys,
                cancel_speed: c_spd,
                no_cancel_on_switch: c_nc,
                cancel_grace_ms: c_grace,
                state: MobaSkillState {
                    phase: SkillPhase::Idle,
                    effective_mode: *cast_mode,
                    started_at: None,
                    phase_at: None,
                    last_tick_at: None,
                    cur_x: anchor.x as f64,
                    cur_y: anchor.y as f64,
                    cancel_start_x: anchor.x as f64,
                    cancel_start_y: anchor.y as f64,
                },
            }
        }
        ControlKind::Rotate {
            center,
            radius,
            starting_angle_deg,
            keys_cw,
            keys_ccw,
            speed,
            activation_delay_ms,
        } => RuntimeControl::Rotate {
            center: *center,
            radius: *radius,
            starting_angle_deg: *starting_angle_deg,
            cw_bindings: compile_bindings(keys_cw),
            ccw_bindings: compile_bindings(keys_ccw),
            speed: *speed,
            activation_delay_ms: *activation_delay_ms,
            state: RotateState {
                active: false,
                cw_held: false,
                ccw_held: false,
                angle_deg: *starting_angle_deg as f64,
                activated_at: None,
                last_tick_at: None,
            },
        },
        ControlKind::EdgeScroll {
            center,
            enabled,
            velocity_x,
            velocity_y,
            margin_x_pct,
            margin_y_pct,
            reset_delay_ms,
            speed_up_factor,
            speed_up_wait_ms,
        } => RuntimeControl::EdgeScroll {
            center: *center,
            enabled: *enabled,
            velocity_x: *velocity_x,
            velocity_y: *velocity_y,
            margin_x_pct: *margin_x_pct,
            margin_y_pct: *margin_y_pct,
            reset_delay_ms: *reset_delay_ms,
            speed_up_factor: *speed_up_factor,
            speed_up_wait_ms: *speed_up_wait_ms,
            state: EdgeScrollState {
                active: false,
                hover_started_at: None,
                recenter_at: None,
                cur_x: center.x as f64,
                cur_y: center.y as f64,
                dir_x: 0.0,
                dir_y: 0.0,
                last_tick_at: None,
            },
        },
        ControlKind::Scroll {
            anchor,
            speed,
            amplitude,
            consume_wheel,
        } => RuntimeControl::Scroll {
            anchor: *anchor,
            speed: *speed,
            amplitude: *amplitude,
            consume_wheel: *consume_wheel,
            state: ScrollGestureState {
                active: false,
                started_at: Instant::now(),
                last_tick_at: None,
                duration_ms: 80.0,
                start_x: anchor.x as f64,
                start_y: anchor.y as f64,
                end_x: anchor.x as f64,
                end_y: anchor.y as f64,
            },
        },
        ControlKind::Tilt {
            keys,
            max_angle_deg,
            speed,
            auto_reset,
            ..
        } => RuntimeControl::Tilt {
            dir_bindings: compile_dir_bindings(keys),
            max_angle_deg: *max_angle_deg,
            speed: *speed,
            auto_reset: *auto_reset,
            state: TiltState {
                dir_held: [false; 4],
                roll_deg: 0.0,
                pitch_deg: 0.0,
                last_emitted: (0.0, 0.0, GRAVITY_MPS2 as f32),
                last_tick_at: None,
            },
        },
        ControlKind::Script {
            anchor,
            keys,
            on_press,
            on_release,
        } => {
            let (press_ops, inline_rel) = parse_script_split(on_press).unwrap_or_else(|err| {
                tracing::warn!(control = %item.id, ?err, "ignoring invalid script lines");
                (Vec::new(), Vec::new())
            });
            let mut rel_ops = inline_rel;
            if let Ok((extra_rel, _)) = parse_script_split(on_release) {
                rel_ops.extend(extra_rel);
            }
            RuntimeControl::Script {
                bindings: compile_bindings(keys),
                state: ScriptState {
                    anchor: *anchor,
                    on_press_ops: press_ops,
                    on_release_ops: rel_ops,
                    running: None,
                },
            }
        }
        ControlKind::GamepadBinding {
            anchor,
            gamepad_button,
            controller_slot,
            mode,
            radius,
            axis_sensitivity,
        } => RuntimeControl::GamepadBinding {
            anchor: *anchor,
            token: normalize_binding_token(gamepad_button),
            controller_slot: *controller_slot,
            mode: *mode,
            radius: *radius,
            axis_sensitivity: *axis_sensitivity,
            active: false,
        },
    }
}

fn control_overlay_info(rt: &RuntimeControl) -> (Point2D, Option<f32>, bool, &'static str) {
    match rt {
        RuntimeControl::Tap { anchor, active, .. } => (*anchor, None, *active, "tap"),
        RuntimeControl::RepeatedTap { anchor, state, .. } => (*anchor, None, state.active, "repeated_tap"),
        RuntimeControl::DPad { center, radius, state, .. } => (*center, Some(*radius), state.touch_active, "dpad"),
        RuntimeControl::AimPanShoot { anchor, state, .. } => (*anchor, None, state.locked && !state.suspended, "aim_pan_shoot"),
        RuntimeControl::FreeLook { anchor, state, .. } => (*anchor, None, state.active, "free_look"),
        RuntimeControl::Swipe { start, state, .. } => (*start, None, state.active, "swipe"),
        RuntimeControl::Zoom { center, state, .. } => (*center, None, state.active, "zoom"),
        RuntimeControl::MobaDPad { center, radius, state, .. } => (*center, Some(*radius), state.active, "moba_dpad"),
        RuntimeControl::MobaSkillPad { anchor, radius, state, .. } => (*anchor, Some(*radius), state.phase != SkillPhase::Idle, "moba_skill_pad"),
        RuntimeControl::Rotate { center, radius, state, .. } => (*center, Some(*radius), state.active, "rotate"),
        RuntimeControl::EdgeScroll { center, state, .. } => (*center, None, state.active, "edge_scroll"),
        RuntimeControl::Scroll { anchor, state, .. } => (*anchor, None, state.active, "scroll"),
        RuntimeControl::Tilt { state, .. } => (Point2D::new(50.0, 50.0), None, state.dir_held.iter().any(|&h| h), "tilt"),
        RuntimeControl::Script { state, .. } => (state.anchor, None, state.running.is_some(), "script"),
        RuntimeControl::GamepadBinding { anchor, radius, active, .. } => (*anchor, Some(*radius), *active, "gamepad_binding"),
    }
}

fn has_dpad_input(state: &DPadState) -> bool {
    state.dir_held.iter().any(|&h| h)
        || state.analog_vec.0.abs() > f64::EPSILON
        || state.analog_vec.1.abs() > f64::EPSILON
}

fn dirs_to_vec(held: [bool; 4]) -> (f64, f64) {
    // [up, left, down, right]
    let mut x = 0.0;
    let mut y = 0.0;
    if held[1] {
        x -= 1.0;
    }
    if held[3] {
        x += 1.0;
    }
    if held[0] {
        y -= 1.0;
    }
    if held[2] {
        y += 1.0;
    }
    if x != 0.0 && y != 0.0 {
        (x * FRAC_1_SQRT_2, y * FRAC_1_SQRT_2)
    } else {
        (x, y)
    }
}

fn compute_dpad_dir(state: &DPadState) -> (f64, f64) {
    if state.dir_held.iter().any(|&h| h) {
        dirs_to_vec(state.dir_held)
    } else {
        let m = state.analog_vec.0.hypot(state.analog_vec.1);
        if m > 1.0 {
            (state.analog_vec.0 / m, state.analog_vec.1 / m)
        } else {
            state.analog_vec
        }
    }
}

fn active_dpad_radius(base_radius: f32, mods: &[(Vec<ComboBinding>, f32)], held: &[bool]) -> f32 {
    for (idx, (_, r)) in mods.iter().enumerate() {
        if held.get(idx).copied().unwrap_or(false) && *r > 0.0 {
            return *r;
        }
    }
    base_radius
}

fn ease_out_quad(t: f64) -> f64 {
    1.0 - (1.0 - t) * (1.0 - t)
}

fn move_toward(current: f64, target: f64, max_delta: f64) -> f64 {
    let diff = target - current;
    if diff.abs() <= max_delta {
        target
    } else {
        current + diff.signum() * max_delta
    }
}

fn safe_camera_bounds(anchor: Point2D, edge_margin_pct: f64) -> (f64, f64, f64, f64) {
    let margin = edge_margin_pct.clamp(3.0, 12.0);
    let vmargin = margin.max(4.0);
    // Only Touch::Begin lands at `anchor`; an active drag can span almost the whole screen
    // without triggering edge gestures or resetting mid-flick.
    let min_x = margin.min((anchor.x as f64 - 8.0).max(3.0));
    let max_x = (100.0 - margin).max((anchor.x as f64 + 8.0).min(97.0));
    let min_y = vmargin.min((anchor.y as f64 - 8.0).max(4.0));
    let max_y = (100.0 - vmargin).max((anchor.y as f64 + 8.0).min(96.0));
    (min_x, max_x, min_y, max_y)
}

fn compute_recenter_anchor(
    anchor: Point2D,
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
    dir: (i8, i8),
) -> (f64, f64) {
    let mut ax = anchor.x as f64;
    let mut ay = anchor.y as f64;
    if dir.0 > 0 {
        ax = (ax - 14.0).max(51.0).min(ax);
    } else if dir.0 < 0 {
        ax = (ax + 8.0).min(73.0).max(ax);
    }
    if dir.1 > 0 {
        ay = (ay - 14.0).max(28.0).min(ay);
    } else if dir.1 < 0 {
        ay = (ay + 12.0).min(60.0).max(ay);
    }
    (
        ax.clamp(min_x + 1.0, max_x - 1.0),
        ay.clamp(min_y + 1.0, max_y - 1.0),
    )
}

fn aim_needs_idle_recenter(
    cur_x: f64,
    cur_y: f64,
    min_x: f64,
    max_x: f64,
    min_y: f64,
    max_y: f64,
) -> bool {
    cur_x <= min_x + AIM_IDLE_EDGE_THRESHOLD_PCT
        || cur_x >= max_x - AIM_IDLE_EDGE_THRESHOLD_PCT
        || cur_y <= min_y + AIM_IDLE_EDGE_THRESHOLD_PCT
        || cur_y >= max_y - AIM_IDLE_EDGE_THRESHOLD_PCT
}

#[allow(clippy::too_many_arguments)]
fn apply_pan_delta(
    control_idx: u16,
    anchor: Point2D,
    dx: f64,
    dy: f64,
    edge_margin_pct: f64,
    recenter_delay_ms: u32,
    pan_interval: Duration,
    pre_paced: bool,
    prev_move_at: Option<Instant>,
    now: Instant,
    vp: &ViewportGeometry,
    state: &mut AimState,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let step_mag = dx.hypot(dy);
    let pan_ms = (pan_interval.as_secs_f64() * 1000.0).max(0.5);
    let raw_dt_ms = prev_move_at
        .map(|t| now.saturating_duration_since(t).as_secs_f64() * 1000.0)
        .unwrap_or(pan_ms);
    let is_after_rest = prev_move_at.is_none() || raw_dt_ms > AIM_VEL_RESET_GAP_MS;
    let dt_ms = if is_after_rest {
        // After a pause, the delta arrived in the active packet interval rather than across the silence.
        pan_ms
    } else {
        raw_dt_ms.clamp(0.125, AIM_VEL_RESET_GAP_MS)
    };
    let inst_vel = step_mag / dt_ms;
    // Always track live swipe speed (even while draining pending deltas) so a slow pan
    // immediately followed by a fast flick never gets trapped at a stale low drain ceiling.
    if state.ema_vel_pct_per_ms <= 1e-6 || is_after_rest {
        state.ema_vel_pct_per_ms = inst_vel;
    } else {
        // Asymmetric time-normalized EMA: fast attack (3 ms) catches sudden slow-to-fast flicks
        // inside a single recenter gap; smoother decay (12 ms) avoids step drops while slowing.
        let tau_ms = if inst_vel > state.ema_vel_pct_per_ms {
            3.0
        } else {
            12.0
        };
        let alpha = 1.0 - (-dt_ms / tau_ms).exp();
        state.ema_vel_pct_per_ms += alpha * (inst_vel - state.ema_vel_pct_per_ms);
    }
    let has_pending = state.pending_dx.abs() > 1e-4 || state.pending_dy.abs() > 1e-4;
    // When upstream evdev coalescing already paced this delta, avoid fighting a second pacer clock;
    // for unpaced sources (Wayland relative_pointer), allow 1/8 interval phase tolerance against
    // scheduling jitter so packets arriving ~100-250 us early do not stall by a full step.
    let pacing_wait = if pre_paced {
        false
    } else {
        let phase_tol = pan_interval / 8;
        let min_step = pan_interval.saturating_sub(phase_tol);
        state.pan_down && state.last_pan_emit_at.is_some_and(|t| now < t + min_step)
    };
    let in_recenter_gap = state.recenter_at.is_some()
        || !state.pan_down
        || state.pan_settle_until.is_some_and(|t| now < t);
    if in_recenter_gap || has_pending || pacing_wait {
        if in_recenter_gap {
            state.pending_from_recenter = true;
        }
        state.pending_dx =
            (state.pending_dx + dx).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        state.pending_dy =
            (state.pending_dy + dy).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        return Ok(());
    }
    apply_pan_step_direct(
        control_idx,
        anchor,
        dx,
        dy,
        edge_margin_pct,
        recenter_delay_ms,
        pan_interval,
        now,
        vp,
        state,
        pool,
        sink,
    )
}

#[allow(clippy::too_many_arguments)]
fn apply_pan_step_direct(
    control_idx: u16,
    anchor: Point2D,
    dx: f64,
    dy: f64,
    edge_margin_pct: f64,
    recenter_delay_ms: u32,
    pan_interval: Duration,
    now: Instant,
    vp: &ViewportGeometry,
    state: &mut AimState,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let owner = SlotOwner::AimPan { control_idx };
    let (min_x, max_x, min_y, max_y) = safe_camera_bounds(anchor, edge_margin_pct);
    if !state.pan_down {
        let (ax, ay) = compute_recenter_anchor(anchor, min_x, max_x, min_y, max_y, (0, 0));
        state.cur_x = ax;
        state.cur_y = ay;
        let (gx, gy) = vp.norm_to_guest_px(state.cur_x, state.cur_y);
        pool.begin_excluding_slot(owner, gx, gy, state.last_pan_slot, sink)?;
        state.pan_down = true;
        state.last_pan_emit_at = None;
        state.pending_from_recenter = true;
        state.pending_dx =
            (state.pending_dx + dx).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        state.pending_dy =
            (state.pending_dy + dy).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        state.pan_settle_until = Some(now + Duration::from_millis(AIM_RECENTER_SETTLE_MS));
        return Ok(());
    }
    let nx = state.cur_x + dx;
    let ny = state.cur_y + dy;
    if nx <= min_x || nx >= max_x || ny <= min_y || ny >= max_y {
        let dir_x = if nx >= max_x {
            1
        } else if nx <= min_x {
            -1
        } else {
            0
        };
        let dir_y = if ny >= max_y {
            1
        } else if ny <= min_y {
            -1
        } else {
            0
        };
        // Lift immediately at the current coordinate without emitting a redundant edge Update
        // microseconds before End; preserve 100% of (dx, dy) for the next slot's velocity-matched drain.
        state.last_pan_slot = pool.slot_of(&owner);
        pool.end(&owner, sink)?;
        state.pan_down = false;
        state.pan_settle_until = None;
        state.recenter_dir = (dir_x, dir_y);
        state.pending_from_recenter = true;
        state.pending_dx =
            (state.pending_dx + dx).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        state.pending_dy =
            (state.pending_dy + dy).clamp(-AIM_PENDING_CLAMP_PCT, AIM_PENDING_CLAMP_PCT);
        let gap_ms =
            (recenter_delay_ms as u64).clamp(AIM_RECENTER_MIN_GAP_MS, AIM_RECENTER_MAX_GAP_MS);
        state.recenter_at = Some(now + Duration::from_millis(gap_ms));
    } else {
        state.cur_x = nx;
        state.cur_y = ny;
        let (gx, gy) = vp.norm_to_guest_px(nx, ny);
        pool.update(&owner, gx, gy, sink)?;
        state.last_pan_emit_at = Some(match state.last_pan_emit_at {
            Some(prev) => {
                let target = prev + pan_interval;
                if now >= target && now < target + pan_interval {
                    target
                } else {
                    now
                }
            }
            None => now,
        });
    }
    Ok(())
}

fn compute_skill_aim(
    anchor: Point2D,
    hero_origin: Point2D,
    cursor: (f64, f64),
    radius: f32,
    deadzone_radius: f32,
    min_swipe_radius: f32,
    y_axis_ratio: f32,
) -> (f64, f64) {
    let dx = cursor.0 - hero_origin.x as f64;
    let y_scale = if y_axis_ratio > 0.0 {
        y_axis_ratio as f64
    } else {
        1.0
    };
    let dy = (cursor.1 - hero_origin.y as f64) * y_scale;
    let dist = dx.hypot(dy);
    if dist < deadzone_radius as f64 || dist < 1e-4 {
        return (anchor.x as f64, anchor.y as f64);
    }
    let clamped = dist.max(min_swipe_radius as f64).min(radius as f64);
    let tx = (anchor.x as f64 + (dx / dist) * clamped).clamp(0.0, 100.0);
    let ty = (anchor.y as f64 + (dy / dist) * clamped).clamp(0.0, 100.0);
    (tx, ty)
}

fn zoom_finger_positions(
    center: Point2D,
    spread_a: Point2D,
    spread_b: Point2D,
    amplitude: f32,
    progress: f64,
) -> ((f64, f64), (f64, f64)) {
    let amp_scale = (amplitude as f64 / 20.0).clamp(0.25, 4.0);
    let da_x = (spread_a.x - center.x) as f64 * amp_scale;
    let da_y = (spread_a.y - center.y) as f64 * amp_scale;
    let db_x = (spread_b.x - center.x) as f64 * amp_scale;
    let db_y = (spread_b.y - center.y) as f64 * amp_scale;
    let factor = 0.25 + 0.75 * progress.clamp(0.0, 1.0);
    let a = (
        (center.x as f64 + da_x * factor).clamp(0.0, 100.0),
        (center.y as f64 + da_y * factor).clamp(0.0, 100.0),
    );
    let b = (
        (center.x as f64 + db_x * factor).clamp(0.0, 100.0),
        (center.y as f64 + db_y * factor).clamp(0.0, 100.0),
    );
    (a, b)
}

#[allow(clippy::too_many_arguments)]
fn begin_zoom_slots(
    control_idx: u16,
    center: Point2D,
    spread_a: Point2D,
    spread_b: Point2D,
    amplitude: f32,
    progress: f64,
    vp: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let (a, b) = zoom_finger_positions(center, spread_a, spread_b, amplitude, progress);
    let (ax, ay) = vp.norm_to_guest_px(a.0, a.1);
    let (bx, by) = vp.norm_to_guest_px(b.0, b.1);
    pool.begin(
        SlotOwner::Zoom {
            control_idx,
            finger: 0,
        },
        ax,
        ay,
        sink,
    )?;
    pool.begin(
        SlotOwner::Zoom {
            control_idx,
            finger: 1,
        },
        bx,
        by,
        sink,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn update_zoom_slots(
    control_idx: u16,
    center: Point2D,
    spread_a: Point2D,
    spread_b: Point2D,
    amplitude: f32,
    progress: f64,
    vp: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let (a, b) = zoom_finger_positions(center, spread_a, spread_b, amplitude, progress);
    let (ax, ay) = vp.norm_to_guest_px(a.0, a.1);
    let (bx, by) = vp.norm_to_guest_px(b.0, b.1);
    pool.update(
        &SlotOwner::Zoom {
            control_idx,
            finger: 0,
        },
        ax,
        ay,
        sink,
    )?;
    pool.update(
        &SlotOwner::Zoom {
            control_idx,
            finger: 1,
        },
        bx,
        by,
        sink,
    )?;
    Ok(())
}

fn release_zoom_slots(
    control_idx: u16,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    pool.end(
        &SlotOwner::Zoom {
            control_idx,
            finger: 0,
        },
        sink,
    )?;
    pool.end(
        &SlotOwner::Zoom {
            control_idx,
            finger: 1,
        },
        sink,
    )?;
    Ok(())
}

fn rotate_finger_positions(center: Point2D, radius: f32, angle_deg: f64) -> ((f64, f64), (f64, f64)) {
    let rad = angle_deg.to_radians();
    let dx = rad.cos() * radius as f64;
    let dy = rad.sin() * radius as f64;
    (
        (
            (center.x as f64 + dx).clamp(0.0, 100.0),
            (center.y as f64 + dy).clamp(0.0, 100.0),
        ),
        (
            (center.x as f64 - dx).clamp(0.0, 100.0),
            (center.y as f64 - dy).clamp(0.0, 100.0),
        ),
    )
}

fn begin_rotate_slots(
    control_idx: u16,
    center: Point2D,
    radius: f32,
    angle_deg: f64,
    vp: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let (a, b) = rotate_finger_positions(center, radius, angle_deg);
    let (ax, ay) = vp.norm_to_guest_px(a.0, a.1);
    let (bx, by) = vp.norm_to_guest_px(b.0, b.1);
    pool.begin(
        SlotOwner::Rotate {
            control_idx,
            finger: 0,
        },
        ax,
        ay,
        sink,
    )?;
    pool.begin(
        SlotOwner::Rotate {
            control_idx,
            finger: 1,
        },
        bx,
        by,
        sink,
    )?;
    Ok(())
}

fn update_rotate_slots(
    control_idx: u16,
    center: Point2D,
    radius: f32,
    angle_deg: f64,
    vp: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    let (a, b) = rotate_finger_positions(center, radius, angle_deg);
    let (ax, ay) = vp.norm_to_guest_px(a.0, a.1);
    let (bx, by) = vp.norm_to_guest_px(b.0, b.1);
    pool.update(
        &SlotOwner::Rotate {
            control_idx,
            finger: 0,
        },
        ax,
        ay,
        sink,
    )?;
    pool.update(
        &SlotOwner::Rotate {
            control_idx,
            finger: 1,
        },
        bx,
        by,
        sink,
    )?;
    Ok(())
}

fn release_rotate_slots(
    control_idx: u16,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    pool.end(
        &SlotOwner::Rotate {
            control_idx,
            finger: 0,
        },
        sink,
    )?;
    pool.end(
        &SlotOwner::Rotate {
            control_idx,
            finger: 1,
        },
        sink,
    )?;
    Ok(())
}

/// Parses script lines into `(on_press_ops, on_release_ops)`.
fn parse_script_split(lines: &[String]) -> Result<(Vec<ScriptOp>, Vec<ScriptOp>), InputError> {
    let mut press_lines = Vec::new();
    let mut release_lines = Vec::new();
    let mut in_release = false;
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("onrelease") {
            in_release = true;
            continue;
        }
        if in_release {
            release_lines.push(raw.clone());
        } else {
            press_lines.push(raw.clone());
        }
    }
    let press_ops = parse_script_block(&press_lines)?;
    let release_ops = parse_script_block(&release_lines)?;
    Ok((press_ops, release_ops))
}

fn parse_script_block(lines: &[String]) -> Result<Vec<ScriptOp>, InputError> {
    let mut stack: Vec<(Option<u32>, Vec<ScriptOp>)> = vec![(None, Vec::new())];
    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts[0].to_ascii_lowercase();
        let args = &parts[1..];
        let err = |reason: String| InputError::ScriptError {
            line: line_no,
            reason,
        };

        match cmd.as_str() {
            "loop" => {
                if stack.len() > MAX_SCRIPT_LOOP_DEPTH {
                    return Err(err(format!(
                        "loop nesting exceeds maximum depth {MAX_SCRIPT_LOOP_DEPTH}"
                    )));
                }
                let count = match args.first() {
                    Some(c) => Some(
                        c.parse::<u32>()
                            .ok()
                            .filter(|&n| n > 0)
                            .ok_or_else(|| err("loop count must be positive integer".to_string()))?,
                    ),
                    None => None,
                };
                stack.push((count, Vec::new()));
            }
            "loopend" => {
                if stack.len() <= 1 {
                    return Err(err("unmatched loopend".to_string()));
                }
                let (count, body) = stack.pop().expect("len > 1");
                stack
                    .last_mut()
                    .expect("root frame")
                    .1
                    .push(ScriptOp::Loop { count, body });
            }
            "wait" => {
                let ms = args
                    .first()
                    .and_then(|v| v.parse::<u64>().ok())
                    .ok_or_else(|| err("wait requires integer ms".to_string()))?;
                stack.last_mut().expect("root").1.push(ScriptOp::Wait(ms));
            }
            "tap" => {
                if args.first().is_some_and(|a| {
                    a.eq_ignore_ascii_case("anchor") || a.eq_ignore_ascii_case("self")
                }) {
                    if args.len() > 2 {
                        return Err(err("tap anchor accepts at most one integer hold_ms".to_string()));
                    }
                    let hold_ms = if args.len() == 2 {
                        args[1]
                            .parse::<u64>()
                            .map_err(|_| err("invalid tap hold_ms".to_string()))?
                    } else {
                        20
                    };
                    stack
                        .last_mut()
                        .expect("root")
                        .1
                        .push(ScriptOp::TapAnchor { hold_ms });
                } else {
                    if args.len() < 2 {
                        return Err(err("tap requires <x> <y> [...]".to_string()));
                    }
                    let (coord_args, hold_ms) = if !args.len().is_multiple_of(2) {
                        let h = args[args.len() - 1]
                            .parse::<u64>()
                            .map_err(|_| err("invalid tap hold_ms".to_string()))?;
                        (&args[..args.len() - 1], h)
                    } else {
                        (args, 20)
                    };
                    let mut points = Vec::with_capacity(coord_args.len() / 2);
                    for pair in coord_args.as_chunks::<2>().0 {
                        let x = pair[0]
                            .parse::<f64>()
                            .map_err(|_| err("invalid tap x".to_string()))?;
                        let y = pair[1]
                            .parse::<f64>()
                            .map_err(|_| err("invalid tap y".to_string()))?;
                        points.push((x, y));
                    }
                    stack
                        .last_mut()
                        .expect("root")
                        .1
                        .push(ScriptOp::Tap { points, hold_ms });
                }
            }
            "swipe" => {
                if args.len() < 5 || args.len().is_multiple_of(2) {
                    return Err(err("swipe requires <x1> <y1> ... <duration_ms>".to_string()));
                }
                let dur = args[args.len() - 1]
                    .parse::<u64>()
                    .map_err(|_| err("invalid swipe duration_ms".to_string()))?;
                let mut points = Vec::with_capacity((args.len() - 1) / 2);
                for pair in args[..args.len() - 1].as_chunks::<2>().0 {
                    let x = pair[0]
                        .parse::<f64>()
                        .map_err(|_| err("invalid swipe x".to_string()))?;
                    let y = pair[1]
                        .parse::<f64>()
                        .map_err(|_| err("invalid swipe y".to_string()))?;
                    points.push((x, y));
                }
                stack.last_mut().expect("root").1.push(ScriptOp::Swipe {
                    points,
                    duration_ms: dur.max(1),
                });
            }
            "touchdown" => {
                if args.len() != 3 {
                    return Err(err("touchDown requires <slot> <x> <y>".to_string()));
                }
                let slot = args[0]
                    .parse::<u8>()
                    .map_err(|_| err("invalid touch slot".to_string()))?;
                let x = args[1]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch x".to_string()))?;
                let y = args[2]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch y".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::TouchDown { slot, x, y });
            }
            "touchmove" => {
                if args.len() != 3 {
                    return Err(err("touchMove requires <slot> <x> <y>".to_string()));
                }
                let slot = args[0]
                    .parse::<u8>()
                    .map_err(|_| err("invalid touch slot".to_string()))?;
                let x = args[1]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch x".to_string()))?;
                let y = args[2]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch y".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::TouchMove { slot, x, y });
            }
            "touchup" => {
                if args.len() != 1 {
                    return Err(err("touchUp requires <slot>".to_string()));
                }
                let slot = args[0]
                    .parse::<u8>()
                    .map_err(|_| err("invalid touch slot".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::TouchUp { slot });
            }
            "touch" => {
                if args.len() < 3 {
                    return Err(err("touch requires <slot> <x> <y> [down|move|up]".to_string()));
                }
                let slot = args[0]
                    .parse::<u8>()
                    .map_err(|_| err("invalid touch slot".to_string()))?;
                let x = args[1]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch x".to_string()))?;
                let y = args[2]
                    .parse::<f64>()
                    .map_err(|_| err("invalid touch y".to_string()))?;
                let phase = args.get(3).map(|s| s.to_ascii_lowercase());
                let op = match phase.as_deref() {
                    Some("up") => ScriptOp::TouchUp { slot },
                    Some("move") => ScriptOp::TouchMove { slot, x, y },
                    _ => ScriptOp::TouchDown { slot, x, y },
                };
                stack.last_mut().expect("root").1.push(op);
            }
            "dtouch" => {
                if args.len() != 4 {
                    return Err(err("dtouch requires 4 expressions".to_string()));
                }
                let exprs = [
                    DTouchExpr::parse(args[0]).map_err(err)?,
                    DTouchExpr::parse(args[1]).map_err(err)?,
                    DTouchExpr::parse(args[2]).map_err(err)?,
                    DTouchExpr::parse(args[3]).map_err(err)?,
                ];
                stack.last_mut().expect("root").1.push(ScriptOp::DTouch(exprs));
            }
            "mousedown" => {
                if args.len() != 2 {
                    return Err(err("mouseDown requires <x> <y>".to_string()));
                }
                let x = args[0].parse::<f64>().map_err(|_| err("invalid x".to_string()))?;
                let y = args[1].parse::<f64>().map_err(|_| err("invalid y".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::MouseDown { x, y });
            }
            "mouseup" => {
                if args.len() != 2 {
                    return Err(err("mouseUp requires <x> <y>".to_string()));
                }
                let x = args[0].parse::<f64>().map_err(|_| err("invalid x".to_string()))?;
                let y = args[1].parse::<f64>().map_err(|_| err("invalid y".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::MouseUp { x, y });
            }
            "mousemove" => {
                if args.len() != 2 {
                    return Err(err("mouseMove requires <x> <y>".to_string()));
                }
                let x = args[0].parse::<f64>().map_err(|_| err("invalid x".to_string()))?;
                let y = args[1].parse::<f64>().map_err(|_| err("invalid y".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::MouseMove { x, y });
            }
            "mousewheel" => {
                let d = args
                    .first()
                    .and_then(|v| v.parse::<i32>().ok())
                    .ok_or_else(|| err("mousewheel requires integer delta".to_string()))?;
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::MouseWheel(d));
            }
            "keydown" | "keydown2" => {
                let name = args
                    .first()
                    .ok_or_else(|| err("keyDown requires key name".to_string()))?;
                let qc = canonical_name_to_qnum(name)
                    .ok_or_else(|| err(format!("unknown key '{name}'")))?;
                stack.last_mut().expect("root").1.push(ScriptOp::KeyDown(qc));
            }
            "keyup" | "keyup2" => {
                let name = args
                    .first()
                    .ok_or_else(|| err("keyUp requires key name".to_string()))?;
                let qc = canonical_name_to_qnum(name)
                    .ok_or_else(|| err(format!("unknown key '{name}'")))?;
                stack.last_mut().expect("root").1.push(ScriptOp::KeyUp(qc));
            }
            "text" => {
                let payload = trimmed
                    .split_once(char::is_whitespace)
                    .map(|(_, rest)| rest.trim().to_string())
                    .unwrap_or_default();
                if payload.is_empty() {
                    return Err(err("text requires payload".to_string()));
                }
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::Text(payload));
            }
            "abort" => stack.last_mut().expect("root").1.push(ScriptOp::Abort),
            "entershoot" => stack.last_mut().expect("root").1.push(ScriptOp::EnterShoot),
            "exitshoot" => stack.last_mut().expect("root").1.push(ScriptOp::ExitShoot),
            "toggleshoot" => stack.last_mut().expect("root").1.push(ScriptOp::ToggleShoot),
            "togglecursor" => {
                let resume_rect = if args.is_empty() {
                    None
                } else if args.len() == 4 {
                    let mut coords = [0.0f64; 4];
                    for (slot, raw) in coords.iter_mut().zip(args.iter()) {
                        let val = raw
                            .parse::<f64>()
                            .ok()
                            .filter(|v| v.is_finite() && (0.0..=100.0).contains(v));
                        *slot = val.ok_or_else(|| {
                            err("toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2".to_string())
                        })?;
                    }
                    if !(coords[0] < coords[2] && coords[1] < coords[3]) {
                        return Err(err(
                            "toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2"
                                .to_string(),
                        ));
                    }
                    Some((coords[0], coords[1], coords[2], coords[3]))
                } else {
                    return Err(err(
                        "toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2"
                            .to_string(),
                    ));
                };
                stack
                    .last_mut()
                    .expect("root")
                    .1
                    .push(ScriptOp::ToggleCursor { resume_rect });
            }
            "onmousemove" | "onkeypressed" => {}
            _ => {
                return Err(InputError::UnknownScriptCommand {
                    line: line_no,
                    command: parts[0].to_string(),
                });
            }
        }
    }

    if stack.len() != 1 {
        return Err(InputError::ScriptError {
            line: lines.len(),
            reason: "unclosed loop block".to_string(),
        });
    }
    Ok(stack.pop().expect("root").1)
}

fn advance_script(
    control_idx: u16,
    state: &mut ScriptState,
    now: Instant,
    cursor: (f64, f64),
    vp: &ViewportGeometry,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<Option<ScriptAimAction>, InputError> {
    let anchor = state.anchor;
    let Some(active) = state.running.as_mut() else {
        return Ok(None);
    };

    // Enforce global script wall-clock timeout and step cap.
    if now.saturating_duration_since(active.started_at) >= MAX_SCRIPT_DURATION
        || active.steps_executed >= MAX_SCRIPT_STEPS
        || active.iterations_executed >= MAX_SCRIPT_ITERATIONS
    {
        cleanup_script(control_idx, state, pool, sink)?;
        return Ok(None);
    }

    // Complete pending tap hold release.
    if let Some((slots, rel_at)) = &active.pending_tap_release {
        if now < *rel_at {
            return Ok(None);
        }
        let release = slots.clone();
        active.pending_tap_release = None;
        for s in release {
            pool.end(
                &SlotOwner::Script {
                    control_idx,
                    slot_hint: s,
                },
                sink,
            )?;
            active.held_slots.remove(&s);
        }
    }

    // Advance active polyline swipe.
    if let Some(sw) = active.active_swipe.as_mut() {
        let elapsed = now.saturating_duration_since(sw.started_at).as_secs_f64() * 1000.0;
        let t = (elapsed / sw.duration_ms.max(1.0)).clamp(0.0, 1.0);
        let (ix, iy) = sample_polyline(&sw.points, t);
        let (gx, gy) = vp.norm_to_guest_px(ix, iy);
        let slot = sw.slot;
        let owner = SlotOwner::Script {
            control_idx,
            slot_hint: slot,
        };
        pool.update(&owner, gx, gy, sink)?;
        if t < 1.0 {
            sw.last_tick_at = Some(now);
            return Ok(None);
        }
        pool.end_at(&owner, gx, gy, sink)?;
        active.held_slots.remove(&slot);
        active.active_swipe = None;
    }

    if let Some(resume) = active.resume_at {
        if now < resume {
            return Ok(None);
        }
        active.resume_at = None;
    }

    while let Some(frame) = active.stack.last_mut() {
        if active.steps_executed >= MAX_SCRIPT_STEPS
            || active.iterations_executed >= MAX_SCRIPT_ITERATIONS
        {
            cleanup_script(control_idx, state, pool, sink)?;
            return Ok(None);
        }
        if frame.ip >= frame.ops.len() {
            if frame.is_loop {
                active.iterations_executed = active.iterations_executed.saturating_add(1);
                if active.iterations_executed >= MAX_SCRIPT_ITERATIONS {
                    cleanup_script(control_idx, state, pool, sink)?;
                    return Ok(None);
                }
                let repeat = match frame.remaining_loops.as_mut() {
                    Some(rem) => {
                        if *rem > 1 {
                            *rem -= 1;
                            true
                        } else {
                            false
                        }
                    }
                    None => true,
                };
                if repeat {
                    let spun_zero_time = now.saturating_duration_since(frame.iter_started_at).is_zero();
                    frame.ip = 0;
                    frame.iter_started_at = now;
                    if spun_zero_time {
                        active.resume_at = Some(now + SCRIPT_LOOP_MIN_WAIT);
                        return Ok(None);
                    }
                    continue;
                }
            }
            active.stack.pop();
            continue;
        }

        let op = frame.ops[frame.ip].clone();
        frame.ip += 1;
        active.steps_executed = active.steps_executed.saturating_add(1);

        match op {
            ScriptOp::Wait(ms) => {
                active.resume_at = Some(now + Duration::from_millis(ms.max(1)));
                return Ok(None);
            }
            ScriptOp::Tap { points, hold_ms } => {
                let mut slots = Vec::with_capacity(points.len());
                for (idx, (x, y)) in points.into_iter().enumerate() {
                    let slot = (idx as u8) % 8;
                    let (gx, gy) = vp.norm_to_guest_px(x, y);
                    pool.begin(
                        SlotOwner::Script {
                            control_idx,
                            slot_hint: slot,
                        },
                        gx,
                        gy,
                        sink,
                    )?;
                    active.held_slots.insert(slot);
                    slots.push(slot);
                }
                active.pending_tap_release =
                    Some((slots, now + Duration::from_millis(hold_ms.max(1))));
                return Ok(None);
            }
            ScriptOp::TapAnchor { hold_ms } => {
                let (gx, gy) = vp.norm_to_guest_px(anchor.x as f64, anchor.y as f64);
                pool.begin(
                    SlotOwner::Script {
                        control_idx,
                        slot_hint: 0,
                    },
                    gx,
                    gy,
                    sink,
                )?;
                active.held_slots.insert(0);
                active.pending_tap_release =
                    Some((vec![0], now + Duration::from_millis(hold_ms.max(1))));
                return Ok(None);
            }
            ScriptOp::Swipe {
                points,
                duration_ms,
            } => {
                if let Some((sx, sy)) = points.first().copied() {
                    let (gx, gy) = vp.norm_to_guest_px(sx, sy);
                    pool.begin(
                        SlotOwner::Script {
                            control_idx,
                            slot_hint: 0,
                        },
                        gx,
                        gy,
                        sink,
                    )?;
                    active.held_slots.insert(0);
                    active.active_swipe = Some(ScriptSwipeState {
                        points,
                        started_at: now,
                        last_tick_at: Some(now),
                        duration_ms: duration_ms as f64,
                        slot: 0,
                    });
                    return Ok(None);
                }
            }
            ScriptOp::TouchDown { slot, x, y } => {
                let (gx, gy) = vp.norm_to_guest_px(x, y);
                pool.begin(
                    SlotOwner::Script {
                        control_idx,
                        slot_hint: slot,
                    },
                    gx,
                    gy,
                    sink,
                )?;
                active.held_slots.insert(slot);
            }
            ScriptOp::TouchMove { slot, x, y } => {
                let (gx, gy) = vp.norm_to_guest_px(x, y);
                pool.update(
                    &SlotOwner::Script {
                        control_idx,
                        slot_hint: slot,
                    },
                    gx,
                    gy,
                    sink,
                )?;
            }
            ScriptOp::TouchUp { slot } => {
                pool.end(
                    &SlotOwner::Script {
                        control_idx,
                        slot_hint: slot,
                    },
                    sink,
                )?;
                active.held_slots.remove(&slot);
            }
            ScriptOp::DTouch(exprs) => {
                let x1 = exprs[0].eval(cursor);
                let y1 = exprs[1].eval(cursor);
                let x2 = exprs[2].eval(cursor);
                let y2 = exprs[3].eval(cursor);
                let (gx1, gy1) = vp.norm_to_guest_px(x1, y1);
                let (gx2, gy2) = vp.norm_to_guest_px(x2, y2);
                pool.begin(
                    SlotOwner::Script {
                        control_idx,
                        slot_hint: 0,
                    },
                    gx1,
                    gy1,
                    sink,
                )?;
                pool.begin(
                    SlotOwner::Script {
                        control_idx,
                        slot_hint: 1,
                    },
                    gx2,
                    gy2,
                    sink,
                )?;
                active.held_slots.insert(0);
                active.held_slots.insert(1);
                active.pending_tap_release = Some((vec![0, 1], now + Duration::from_millis(20)));
                return Ok(None);
            }
            ScriptOp::MouseDown { x, y } => {
                let (gx, gy) = vp.norm_to_guest_px(x, y);
                pool.begin(
                    SlotOwner::Script {
                        control_idx,
                        slot_hint: 0,
                    },
                    gx,
                    gy,
                    sink,
                )?;
                active.held_slots.insert(0);
            }
            ScriptOp::MouseMove { x, y } => {
                let (gx, gy) = vp.norm_to_guest_px(x, y);
                pool.update(
                    &SlotOwner::Script {
                        control_idx,
                        slot_hint: 0,
                    },
                    gx,
                    gy,
                    sink,
                )?;
            }
            ScriptOp::MouseUp { x, y } => {
                let (gx, gy) = vp.norm_to_guest_px(x, y);
                pool.end_at(
                    &SlotOwner::Script {
                        control_idx,
                        slot_hint: 0,
                    },
                    gx,
                    gy,
                    sink,
                )?;
                active.held_slots.remove(&0);
            }
            ScriptOp::MouseWheel(delta) => {
                if delta != 0 {
                    let dir = delta.signum() as f64;
                    let (sx, sy) = vp.norm_to_guest_px(cursor.0, cursor.1);
                    let (ex, ey) = vp.norm_to_guest_px(cursor.0, (cursor.1 - dir * 12.0).clamp(0.0, 100.0));
                    let owner = SlotOwner::Script {
                        control_idx,
                        slot_hint: 250,
                    };
                    pool.begin(owner, sx, sy, sink)?;
                    pool.update(&owner, ex, ey, sink)?;
                    pool.end(&owner, sink)?;
                }
            }
            ScriptOp::KeyDown(qc) => {
                active.held_keys.insert(qc);
                sink.send(GuestInputEvent::Key {
                    qcode: qc,
                    down: true,
                })?;
            }
            ScriptOp::KeyUp(qc) => {
                active.held_keys.remove(&qc);
                sink.send(GuestInputEvent::Key {
                    qcode: qc,
                    down: false,
                })?;
            }
            ScriptOp::Text(payload) => sink.send(GuestInputEvent::Text(payload))?,
            ScriptOp::Loop { count, body } => {
                if !body.is_empty() {
                    active.stack.push(ScriptFrame {
                        ops: body,
                        ip: 0,
                        remaining_loops: count,
                        is_loop: true,
                        iter_started_at: now,
                    });
                }
            }
            ScriptOp::Abort => {
                cleanup_script(control_idx, state, pool, sink)?;
                return Ok(None);
            }
            ScriptOp::EnterShoot => return Ok(Some(ScriptAimAction::Enter)),
            ScriptOp::ExitShoot => return Ok(Some(ScriptAimAction::Exit)),
            ScriptOp::ToggleShoot => return Ok(Some(ScriptAimAction::Toggle)),
            ScriptOp::ToggleCursor { resume_rect } => {
                return Ok(Some(ScriptAimAction::ToggleSuspend { resume_rect }));
            }
        }
    }

    cleanup_script(control_idx, state, pool, sink)?;
    Ok(None)
}

fn cleanup_script(
    control_idx: u16,
    state: &mut ScriptState,
    pool: &mut TouchPool,
    sink: &mut dyn InputSink,
) -> Result<(), InputError> {
    if let Some(done) = state.running.take() {
        for s in done.held_slots {
            pool.end(
                &SlotOwner::Script {
                    control_idx,
                    slot_hint: s,
                },
                sink,
            )?;
        }
        for qcode in done.held_keys {
            sink.send(GuestInputEvent::Key { qcode, down: false })?;
        }
    }
    Ok(())
}

fn sample_polyline(points: &[(f64, f64)], t: f64) -> (f64, f64) {
    if points.is_empty() {
        return (50.0, 50.0);
    }
    if points.len() == 1 {
        return points[0];
    }
    let segs = points.len() - 1;
    let scaled = (t.clamp(0.0, 1.0)) * segs as f64;
    let idx = (scaled.floor() as usize).min(segs - 1);
    let local_t = (scaled - idx as f64).clamp(0.0, 1.0);
    let a = points[idx];
    let b = points[idx + 1];
    (
        (a.0 + (b.0 - a.0) * local_t).clamp(0.0, 100.0),
        (a.1 + (b.1 - a.1) * local_t).clamp(0.0, 100.0),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use qp_core::keymap::{
        ExclusiveConfig, OverlayConfig, RecenterConfig, SchemeOrigin, SCHEMA_VERSION,
    };

    #[derive(Default)]
    struct VecSink(Vec<GuestInputEvent>);
    impl InputSink for VecSink {
        fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
            self.0.push(event);
            Ok(())
        }
    }

    fn fps_scheme() -> ControlSchemeFile {
        ControlSchemeFile {
            schema_version: SCHEMA_VERSION,
            package_id: "com.test.fps".to_string(),
            unmapped_key_policy: UnmappedKeyPolicy::Suppress,
            active_scheme_id: "fps".to_string(),
            schemes: vec![ControlScheme {
                id: "fps".to_string(),
                name: "FPS".to_string(),
                origin: SchemeOrigin::User,
                bookmarked: false,
                keyboard_layout: "en-US".to_string(),
                overlay_opacity: 0.7,
                controls: vec![
                    ControlItem {
                        id: "tap_jump".to_string(),
                        category: "action".to_string(),
                        label: LocalizedText::new("Jump", "Jump"),
                        overlay: OverlayConfig::default(),
                        exclusive: ExclusiveConfig::default(),
                        note: None,
                        kind: ControlKind::Tap {
                            anchor: Point2D::new(80.0, 75.0),
                            keys: vec!["Space".to_string()],
                        },
                    },
                    ControlItem {
                        id: "aim".to_string(),
                        category: "aim".to_string(),
                        label: LocalizedText::new("Aim", "Aim"),
                        overlay: OverlayConfig::default(),
                        exclusive: ExclusiveConfig::default(),
                        note: None,
                        kind: ControlKind::AimPanShoot {
                            anchor: Point2D::new(60.0, 50.0),
                            toggle_keys: vec!["F1".to_string()],
                            suspend_keys: vec!["AltLeft".to_string()],
                            sensitivity_x: 1.0,
                            sensitivity_ratio_y: 1.0,
                            mouse_acceleration: false,
                            recenter: RecenterConfig {
                                edge_margin_pct: 5.0,
                                delay_ms: 2,
                            },
                            fire: None,
                            free_look: None,
                            ads_modifier: None,
                            gamepad_stick: None,
                            gamepad_sensitivity: 1.0,
                            auto_disable: false,
                        },
                    },
                ],
            }],
            gamepad_settings: Default::default(),
        }
    }

    #[test]
    fn aim_lock_cache_and_compact_overlay_active_state_stay_in_sync() {
        let mut eng = KeymapperEngine::new(fps_scheme(), ViewportGeometry::new(1600, 900), 10);
        let mut sink = VecSink::default();
        let t0 = Instant::now();
        eng.handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink).unwrap();
        assert!(!eng.is_pointer_locked());
        assert!(!eng.is_aim_suspended());

        // Zero-alloc Cow key press activates Tap control #0 without marking layout dirty.
        let _ = eng.take_overlay_layout_dirty();
        let _ = eng.take_overlay_dirty();
        eng.handle_event(
            HostInputEvent::KeyDownCow {
                key: Cow::Borrowed("Space"),
                qcode: Some(0x39),
            },
            t0,
            &mut sink,
        )
        .unwrap();
        assert!(eng.take_overlay_dirty());
        assert!(!eng.take_overlay_layout_dirty());
        let active = eng.overlay_active_state();
        assert!(active.is_active(0));
        assert!(!active.is_active(1));

        // Toggle aim lock via Cow key -> cached lock becomes true, suspend toggles cleanly.
        eng.handle_event(
            HostInputEvent::KeyDownCow {
                key: Cow::Borrowed("F1"),
                qcode: Some(0x3b),
            },
            t0 + Duration::from_millis(2),
            &mut sink,
        )
        .unwrap();
        assert!(eng.is_pointer_locked());
        assert!(eng.overlay_active_state().aim_locked);
        assert!(eng.overlay_active_state().is_active(1));

        eng.handle_event(
            HostInputEvent::KeyDownCow {
                key: Cow::Borrowed("AltLeft"),
                qcode: Some(0x38),
            },
            t0 + Duration::from_millis(4),
            &mut sink,
        )
        .unwrap();
        assert!(!eng.is_pointer_locked());
        assert!(eng.is_aim_suspended());

        eng.handle_event(
            HostInputEvent::KeyUpCow {
                key: Cow::Borrowed("AltLeft"),
                qcode: Some(0x38),
            },
            t0 + Duration::from_millis(6),
            &mut sink,
        )
        .unwrap();
        assert!(eng.is_pointer_locked());
        assert!(!eng.is_aim_suspended());

        // Focus loss clears cached aim lock immediately.
        eng.handle_event(
            HostInputEvent::FocusChanged(false),
            t0 + Duration::from_millis(8),
            &mut sink,
        )
        .unwrap();
        assert!(!eng.is_pointer_locked());
        assert!(!eng.is_aim_suspended());
    }

    #[test]
    fn pre_paced_evdev_pan_does_not_stall_on_early_jitter_and_ultra_fps_uses_1ms() {
        assert_eq!(pan_interval_for_target_fps(60), Duration::from_millis(2));
        assert_eq!(pan_interval_for_target_fps(240), Duration::from_millis(2));
        assert_eq!(pan_interval_for_target_fps(241), Duration::from_millis(1));
        assert_eq!(pan_interval_for_target_fps(1000), Duration::from_millis(1));

        let mut eng = KeymapperEngine::new(fps_scheme(), ViewportGeometry::new(1600, 900), 10);
        let mut sink = VecSink::default();
        let t0 = Instant::now();
        eng.handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink).unwrap();
        eng.handle_event(
            HostInputEvent::KeyDownCow {
                key: Cow::Borrowed("F1"),
                qcode: None,
            },
            t0,
            &mut sink,
        )
        .unwrap();
        sink.0.clear();

        // First pre-paced evdev delta at t0, second arriving 1900 us later (100 us early jitter):
        // must emit immediately without getting trapped in a 2 ms second-pacer stall.
        eng.handle_event(
            HostInputEvent::MouseMoveRelPaced { dx: 10.0, dy: 0.0 },
            t0,
            &mut sink,
        )
        .unwrap();
        eng.handle_event(
            HostInputEvent::MouseMoveRelPaced { dx: 10.0, dy: 0.0 },
            t0 + Duration::from_micros(1900),
            &mut sink,
        )
        .unwrap();
        let updates = sink
            .0
            .iter()
            .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
            .count();
        assert_eq!(updates, 2, "pre-paced evdev motion must not stall on sub-ms phase jitter");

        // Ultra-high FPS (480 Hz) lowers engine pan pacing interval to 1 ms.
        eng.set_target_fps(480);
        assert_eq!(eng.pan_step_interval(), Duration::from_millis(1));
        sink.0.clear();
        let t1 = t0 + Duration::from_millis(10);
        eng.handle_event(HostInputEvent::MouseMoveRel { dx: 8.0, dy: 0.0 }, t1, &mut sink)
            .unwrap();
        eng.handle_event(
            HostInputEvent::MouseMoveRel { dx: 8.0, dy: 0.0 },
            t1 + Duration::from_millis(1),
            &mut sink,
        )
        .unwrap();
        let updates_1ms = sink
            .0
            .iter()
            .filter(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Update, .. }))
            .count();
        assert_eq!(updates_1ms, 2, "1 ms pan cadence must emit back-to-back 1 ms deltas at >240 Hz");
    }

    #[test]
    fn localized_text_ime_layout_and_meta_blocking_work_across_gate_states() {
        assert_eq!(canonical_name_to_qnum("AndroidRecent"), Some(0x8b));

        let mut eng = KeymapperEngine::new(fps_scheme(), ViewportGeometry::new(1600, 900), 10);
        let mut sink = VecSink::default();
        let t0 = Instant::now();
        eng.handle_event(HostInputEvent::FocusChanged(true), t0, &mut sink).unwrap();

        // 1. In MappingActive on Russian layout, physical Space still fires mapped touch (not Text).
        eng.handle_event(
            HostInputEvent::KeyDownLocalized {
                key: Cow::Borrowed("Space"),
                qcode: Some(0x39),
                layout_qcode: Some(0x39),
                text: Some(' '),
            },
            t0,
            &mut sink,
        )
        .unwrap();
        assert!(
            sink.0.iter().any(|e| matches!(e, GuestInputEvent::Touch { kind: TouchKind::Begin, .. })),
            "MappingActive must use physical keybindings even when printable text is present"
        );
        assert!(!sink.0.iter().any(|e| matches!(e, GuestInputEvent::Text(_))));
        eng.handle_event(
            HostInputEvent::KeyUpLocalized {
                key: Cow::Borrowed("Space"),
                qcode: Some(0x39),
                layout_qcode: Some(0x39),
            },
            t0,
            &mut sink,
        )
        .unwrap();

        // 2. MetaLeft / MetaRight (Win key) must NEVER forward to Android in any gate state.
        sink.0.clear();
        for bypass in [false, true] {
            eng.handle_event(HostInputEvent::SetBypass(bypass), t0, &mut sink).unwrap();
            eng.handle_event(
                HostInputEvent::KeyDownLocalized {
                    key: Cow::Borrowed("MetaLeft"),
                    qcode: Some(0xdb),
                    layout_qcode: None,
                    text: None,
                },
                t0,
                &mut sink,
            )
            .unwrap();
            eng.handle_event(
                HostInputEvent::KeyUpLocalized {
                    key: Cow::Borrowed("MetaLeft"),
                    qcode: Some(0xdb),
                    layout_qcode: None,
                },
                t0,
                &mut sink,
            )
            .unwrap();
            eng.handle_event(
                HostInputEvent::KeyDown {
                    key: "MetaRight".into(),
                    qcode: Some(0xdc),
                },
                t0,
                &mut sink,
            )
            .unwrap();
        }
        assert!(
            !sink.0.iter().any(|e| matches!(e, GuestInputEvent::Key { qcode: 0xdb | 0xdc, .. })),
            "Win/Meta keys must never be forwarded to Android"
        );

        // 3. When IME is active (in RawBypass AND TextImeAutoSuspend), Cyrillic and Latin printable
        // keys emit GuestInputEvent::Text without stray hardware KeyUp releases, while Backspace
        // still forwards over virtio-keyboard.
        for bypass in [true, false] {
            eng.handle_event(HostInputEvent::SetBypass(bypass), t0, &mut sink).unwrap();
            eng.handle_event(HostInputEvent::ImeActive(true), t0, &mut sink).unwrap();
            sink.0.clear();

            // Physical KeyF (0x21) in Russian layout produces 'а'.
            eng.handle_event(
                HostInputEvent::KeyDownLocalized {
                    key: Cow::Borrowed("F"),
                    qcode: Some(0x21),
                    layout_qcode: None,
                    text: Some('а'),
                },
                t0,
                &mut sink,
            )
            .unwrap();
            eng.handle_event(
                HostInputEvent::KeyUpLocalized {
                    key: Cow::Borrowed("F"),
                    qcode: Some(0x21),
                    layout_qcode: None,
                },
                t0,
                &mut sink,
            )
            .unwrap();
            // Backspace has text=None and must pass through as hardware key 0x0e.
            eng.handle_event(
                HostInputEvent::KeyDownLocalized {
                    key: Cow::Borrowed("Backspace"),
                    qcode: Some(0x0e),
                    layout_qcode: None,
                    text: None,
                },
                t0,
                &mut sink,
            )
            .unwrap();
            eng.handle_event(
                HostInputEvent::KeyUpLocalized {
                    key: Cow::Borrowed("Backspace"),
                    qcode: Some(0x0e),
                    layout_qcode: None,
                },
                t0,
                &mut sink,
            )
            .unwrap();
            assert_eq!(
                sink.0,
                vec![
                    GuestInputEvent::Text("а".to_string()),
                    GuestInputEvent::Key { qcode: 0x0e, down: true },
                    GuestInputEvent::Key { qcode: 0x0e, down: false },
                ],
                "bypass={bypass} IME routing mismatch"
            );
        }

        // 4. RawBypass with IME inactive uses layout_qcode for AZERTY/QWERTZ ASCII and releases
        // the exact pressed qcode even if the layout changes before KeyUp.
        eng.handle_event(HostInputEvent::ImeActive(false), t0, &mut sink).unwrap();
        eng.handle_event(HostInputEvent::SetBypass(true), t0, &mut sink).unwrap();
        sink.0.clear();
        eng.handle_event(
            HostInputEvent::KeyDownLocalized {
                key: Cow::Borrowed("Q"),
                qcode: Some(0x10),
                layout_qcode: Some(0x1e), // AZERTY 'a' on physical Q
                text: Some('a'),
            },
            t0,
            &mut sink,
        )
        .unwrap();
        eng.handle_event(
            HostInputEvent::KeyUpLocalized {
                key: Cow::Borrowed("Q"),
                qcode: Some(0x10),
                layout_qcode: Some(0x10), // layout switched mid-hold
            },
            t0,
            &mut sink,
        )
        .unwrap();
        assert_eq!(
            sink.0,
            vec![
                GuestInputEvent::Key { qcode: 0x1e, down: true },
                GuestInputEvent::Key { qcode: 0x1e, down: false },
            ]
        );
    }
}
