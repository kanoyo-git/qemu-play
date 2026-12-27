use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::models::LocalizedText;

pub const MAX_BOOKMARKED_SCHEMES: usize = 5;
pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_SCRIPT_LOOP_DEPTH: usize = 4;

const DEFAULT_PROFILE_JSON: &str = include_str!("../../../assets/profiles/default.json");
const HCR2_PROFILE_JSON: &str = include_str!("../../../assets/profiles/com.fingersoft.hcr2.json");
const STANDOFF2_PROFILE_JSON: &str =
    include_str!("../../../assets/profiles/com.axlebolt.standoff2.json");
const SUBWAYSURF_PROFILE_JSON: &str =
    include_str!("../../../assets/profiles/com.kiloo.subwaysurf.json");
const STK_PROFILE_JSON: &str = include_str!("../../../assets/profiles/org.supertuxkart.stk.json");
const BRAWLSTARS_PROFILE_JSON: &str =
    include_str!("../../../assets/profiles/com.supercell.brawlstars.json");
const PRESET_FPS_JSON: &str =
    include_str!("../../../assets/profiles/preset.fps_shooter.json");
const PRESET_MOBA_JSON: &str =
    include_str!("../../../assets/profiles/preset.moba_arena.json");
const PRESET_RACING_PEDALS_JSON: &str =
    include_str!("../../../assets/profiles/preset.racing_pedals.json");
const PRESET_RACING_STEER_JSON: &str =
    include_str!("../../../assets/profiles/preset.racing_steer.json");
const PRESET_RUNNER_SWIPE_JSON: &str =
    include_str!("../../../assets/profiles/preset.runner_swipe.json");

#[derive(Debug, Error)]
pub enum KeymapError {
    #[error("failed to parse keymap JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unsupported keymap schema version: {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("control scheme file must contain at least one scheme")]
    EmptySchemes,
    #[error("duplicate scheme id '{0}'")]
    DuplicateSchemeId(String),
    #[error("active_scheme_id '{0}' does not exist in schemes")]
    MissingActiveScheme(String),
    #[error("too many bookmarked schemes ({count}); maximum is {max}")]
    TooManyBookmarks { count: usize, max: usize },
    #[error("scheme '{scheme}': overlay opacity {value} out of range 0.0..=1.0")]
    InvalidOpacity { scheme: String, value: f32 },
    #[error("scheme '{scheme}': duplicate or empty control id '{control}'")]
    InvalidControlId { scheme: String, control: String },
    #[error("scheme '{scheme}', control '{control}': coordinate ({x}, {y}) out of bounds")]
    OutOfBoundsCoordinate {
        scheme: String,
        control: String,
        x: f32,
        y: f32,
    },
    #[error("scheme '{scheme}', control '{control}': invalid parameter '{field}': {reason}")]
    InvalidParameter {
        scheme: String,
        control: String,
        field: &'static str,
        reason: String,
    },
    #[error("scheme '{scheme}', control '{control}': script syntax error on line {line}: {reason}")]
    ScriptSyntax {
        scheme: String,
        control: String,
        line: usize,
        reason: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UnmappedKeyPolicy {
    #[default]
    Forward,
    Suppress,
    MappedOnly,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SchemeOrigin {
    #[default]
    Builtin,
    User,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GamepadMode {
    #[default]
    Mapped,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GamepadStick {
    LeftStick,
    RightStick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FreeLookInputMode {
    Keyboard,
    #[default]
    Mouse,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MobaCastMode {
    #[default]
    Quick,
    Auto,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum GamepadBindingMode {
    #[default]
    Tap,
    Hold,
    StickDrag,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Point2D {
    pub x: f32,
    pub y: f32,
}

impl Point2D {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn is_valid_normalized(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && (0.0..=100.0).contains(&self.x)
            && (0.0..=100.0).contains(&self.y)
    }

    pub fn is_valid_swipe_end(&self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && (-60.0..=160.0).contains(&self.x)
            && (-60.0..=160.0).contains(&self.y)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OverlayConfig {
    pub visible: bool,
    pub offset_x: f32,
    pub offset_y: f32,
}

impl Default for OverlayConfig {
    fn default() -> Self {
        Self {
            visible: true,
            offset_x: 0.0,
            offset_y: 0.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExclusiveConfig {
    pub enabled: bool,
    pub delay_ms: u32,
}

impl Default for ExclusiveConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            delay_ms: 200,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DirectionKeys {
    pub up: Vec<String>,
    pub left: Vec<String>,
    pub down: Vec<String>,
    pub right: Vec<String>,
}

impl DirectionKeys {
    pub fn all_bindings(&self) -> impl Iterator<Item = &String> {
        self.up
            .iter()
            .chain(self.left.iter())
            .chain(self.down.iter())
            .chain(self.right.iter())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SpeedModifier {
    pub keys: Vec<String>,
    pub radius: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecenterConfig {
    pub edge_margin_pct: f32,
    pub delay_ms: u32,
}

impl Default for RecenterConfig {
    fn default() -> Self {
        Self {
            edge_margin_pct: 4.0,
            delay_ms: 25,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubActionPoint {
    pub enabled: bool,
    pub anchor: Option<Point2D>,
    pub keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdsModifier {
    pub keys: Vec<String>,
    pub sensitivity_multiplier: f32,
    pub hold_mode: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MobaCancelConfig {
    pub enabled: bool,
    pub anchor: Option<Point2D>,
    pub keys: Vec<String>,
    pub speed: f32,
    pub no_cancel_on_switch: bool,
    pub grace_ms: u32,
}

impl Default for MobaCancelConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            anchor: None,
            keys: Vec::new(),
            speed: 300.0,
            no_cancel_on_switch: false,
            grace_ms: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadSettings {
    pub detection_enabled: bool,
    pub mode: GamepadMode,
    pub inner_deadzone: f32,
    pub outer_deadzone: f32,
    pub response_curve_gamma: f32,
}

impl Default for GamepadSettings {
    fn default() -> Self {
        Self {
            detection_enabled: true,
            mode: GamepadMode::Mapped,
            inner_deadzone: 0.15,
            outer_deadzone: 0.95,
            response_curve_gamma: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ControlKind {
    Tap {
        anchor: Point2D,
        keys: Vec<String>,
    },
    RepeatedTap {
        anchor: Point2D,
        keys: Vec<String>,
        count: u32,
        delay_ms: u32,
        repeat_until_release: bool,
    },
    #[serde(rename = "dpad")]
    DPad {
        center: Point2D,
        radius: f32,
        speed: f32,
        #[serde(default)]
        activation_delay_ms: u32,
        #[serde(default)]
        activation_speed: f32,
        #[serde(default)]
        deadzone_radius: f32,
        #[serde(default)]
        expiry_time_ms: Option<u32>,
        keys: DirectionKeys,
        #[serde(default)]
        gamepad_stick: Option<GamepadStick>,
        #[serde(default)]
        speed_modifiers: Vec<SpeedModifier>,
        #[serde(default)]
        moba_dpad_enabled: bool,
    },
    AimPanShoot {
        anchor: Point2D,
        toggle_keys: Vec<String>,
        #[serde(default)]
        suspend_keys: Vec<String>,
        sensitivity_x: f32,
        sensitivity_ratio_y: f32,
        #[serde(default)]
        mouse_acceleration: bool,
        #[serde(default)]
        recenter: RecenterConfig,
        #[serde(default)]
        fire: Option<SubActionPoint>,
        #[serde(default)]
        free_look: Option<SubActionPoint>,
        #[serde(default)]
        ads_modifier: Option<AdsModifier>,
        #[serde(default)]
        gamepad_stick: Option<GamepadStick>,
        #[serde(default = "default_one")]
        gamepad_sensitivity: f32,
        #[serde(default)]
        auto_disable: bool,
    },
    FreeLook {
        anchor: Point2D,
        #[serde(default)]
        input_mode: FreeLookInputMode,
        #[serde(default)]
        hold_keys: Vec<String>,
        #[serde(default)]
        keys: DirectionKeys,
        #[serde(default = "default_one")]
        sensitivity: f32,
        #[serde(default = "default_twenty")]
        speed: f32,
        #[serde(default)]
        mouse_acceleration: bool,
        #[serde(default = "default_fifty")]
        edge_reset_ms: u32,
    },
    Swipe {
        start: Point2D,
        end: Point2D,
        #[serde(default = "default_two_hundred")]
        speed: f32,
        #[serde(default)]
        hold: bool,
        #[serde(default)]
        cancel_on_release: bool,
        keys: Vec<String>,
    },
    Zoom {
        center: Point2D,
        spread_a: Point2D,
        spread_b: Point2D,
        #[serde(default)]
        keys_in: Vec<String>,
        #[serde(default)]
        keys_out: Vec<String>,
        #[serde(default)]
        wheel_modifier: Vec<String>,
        #[serde(default = "default_one")]
        speed: f32,
        #[serde(default = "default_twenty")]
        amplitude: f32,
        #[serde(default = "default_one")]
        acceleration: f32,
        #[serde(default = "default_true")]
        consume_wheel: bool,
    },
    MobaDPad {
        center: Point2D,
        radius: f32,
        hero_origin: Point2D,
        move_keys: Vec<String>,
        #[serde(default = "default_two_hundred")]
        dpad_speed: f32,
        #[serde(default = "default_seventeen")]
        hero_speed: f32,
    },
    MobaSkillPad {
        anchor: Point2D,
        #[serde(default)]
        hero_origin: Option<Point2D>,
        radius: f32,
        #[serde(default)]
        deadzone_radius: f32,
        #[serde(default = "default_one")]
        y_axis_ratio: f32,
        #[serde(default)]
        cast_mode: MobaCastMode,
        keys: Vec<String>,
        #[serde(default)]
        autocast_toggle_keys: Vec<String>,
        #[serde(default)]
        stop_movement_on_cast: bool,
        #[serde(default)]
        min_skill_time_ms: u32,
        #[serde(default)]
        min_skill_hold_time_ms: u32,
        #[serde(default)]
        min_swipe_radius: f32,
        #[serde(default = "default_two_hundred")]
        skill_speed: f32,
        #[serde(default)]
        cancel: Option<MobaCancelConfig>,
    },
    Rotate {
        center: Point2D,
        radius: f32,
        #[serde(default)]
        starting_angle_deg: f32,
        #[serde(default)]
        keys_cw: Vec<String>,
        #[serde(default)]
        keys_ccw: Vec<String>,
        #[serde(default = "default_ninety")]
        speed: f32,
        #[serde(default)]
        activation_delay_ms: u32,
    },
    EdgeScroll {
        center: Point2D,
        #[serde(default = "default_true")]
        enabled: bool,
        #[serde(default = "default_eighty")]
        velocity_x: f32,
        #[serde(default = "default_eighty")]
        velocity_y: f32,
        #[serde(default = "default_one")]
        margin_x_pct: f32,
        #[serde(default = "default_one")]
        margin_y_pct: f32,
        #[serde(default = "default_eighty_u32")]
        reset_delay_ms: u32,
        #[serde(default = "default_two")]
        speed_up_factor: f32,
        #[serde(default = "default_two_hundred_u32")]
        speed_up_wait_ms: u32,
    },
    Scroll {
        anchor: Point2D,
        #[serde(default = "default_two_hundred")]
        speed: f32,
        #[serde(default = "default_twenty")]
        amplitude: f32,
        #[serde(default = "default_true")]
        consume_wheel: bool,
    },
    Tilt {
        anchor: Point2D,
        #[serde(default = "default_ten")]
        radius: f32,
        #[serde(default)]
        keys: DirectionKeys,
        #[serde(default = "default_twenty")]
        max_angle_deg: f32,
        #[serde(default = "default_ninety")]
        speed: f32,
        #[serde(default = "default_true")]
        auto_reset: bool,
    },
    Script {
        anchor: Point2D,
        keys: Vec<String>,
        #[serde(default)]
        on_press: Vec<String>,
        #[serde(default)]
        on_release: Vec<String>,
    },
    GamepadBinding {
        anchor: Point2D,
        gamepad_button: String,
        #[serde(default)]
        controller_slot: u8,
        #[serde(default)]
        mode: GamepadBindingMode,
        #[serde(default = "default_ten")]
        radius: f32,
        #[serde(default = "default_one")]
        axis_sensitivity: f32,
    },
}

fn default_true() -> bool {
    true
}
fn default_one() -> f32 {
    1.0
}
fn default_two() -> f32 {
    2.0
}
fn default_ten() -> f32 {
    10.0
}
fn default_seventeen() -> f32 {
    17.0
}
fn default_twenty() -> f32 {
    20.0
}
fn default_fifty() -> u32 {
    50
}
fn default_eighty() -> f32 {
    80.0
}
fn default_eighty_u32() -> u32 {
    80
}
fn default_ninety() -> f32 {
    90.0
}
fn default_two_hundred() -> f32 {
    200.0
}
fn default_two_hundred_u32() -> u32 {
    200
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlItem {
    pub id: String,
    #[serde(default = "default_category")]
    pub category: String,
    #[serde(default)]
    pub label: LocalizedText,
    #[serde(default)]
    pub overlay: OverlayConfig,
    #[serde(default)]
    pub exclusive: ExclusiveConfig,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(flatten)]
    pub kind: ControlKind,
}

fn default_category() -> String {
    "general".to_string()
}

impl ControlItem {
    pub fn bound_keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        match &self.kind {
            ControlKind::Tap { keys: k, .. }
            | ControlKind::RepeatedTap { keys: k, .. }
            | ControlKind::Swipe { keys: k, .. }
            | ControlKind::Script { keys: k, .. } => keys.extend(k.iter().cloned()),
            ControlKind::DPad {
                keys: dir,
                speed_modifiers,
                ..
            } => {
                keys.extend(dir.all_bindings().cloned());
                for m in speed_modifiers {
                    keys.extend(m.keys.iter().cloned());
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
                keys.extend(toggle_keys.iter().cloned());
                keys.extend(suspend_keys.iter().cloned());
                if let Some(f) = fire {
                    if f.enabled {
                        keys.extend(f.keys.iter().cloned());
                    }
                }
                if let Some(fl) = free_look {
                    if fl.enabled {
                        keys.extend(fl.keys.iter().cloned());
                    }
                }
                if let Some(ads) = ads_modifier {
                    keys.extend(ads.keys.iter().cloned());
                }
            }
            ControlKind::FreeLook {
                hold_keys,
                keys: dir,
                input_mode,
                ..
            } => {
                keys.extend(hold_keys.iter().cloned());
                if *input_mode == FreeLookInputMode::Keyboard {
                    keys.extend(dir.all_bindings().cloned());
                }
            }
            ControlKind::Zoom {
                keys_in, keys_out, ..
            } => {
                keys.extend(keys_in.iter().cloned());
                keys.extend(keys_out.iter().cloned());
            }
            ControlKind::MobaDPad { move_keys, .. } => {
                keys.extend(move_keys.iter().cloned());
            }
            ControlKind::MobaSkillPad {
                keys: k,
                autocast_toggle_keys,
                cancel,
                ..
            } => {
                keys.extend(k.iter().cloned());
                keys.extend(autocast_toggle_keys.iter().cloned());
                if let Some(c) = cancel {
                    if c.enabled {
                        keys.extend(c.keys.iter().cloned());
                    }
                }
            }
            ControlKind::Rotate {
                keys_cw, keys_ccw, ..
            } => {
                keys.extend(keys_cw.iter().cloned());
                keys.extend(keys_ccw.iter().cloned());
            }
            ControlKind::Tilt { keys: dir, .. } => {
                keys.extend(dir.all_bindings().cloned());
            }
            ControlKind::GamepadBinding { gamepad_button, .. } => {
                if !gamepad_button.is_empty() {
                    keys.push(gamepad_button.clone());
                }
            }
            ControlKind::EdgeScroll { .. } | ControlKind::Scroll { .. } => {}
        }
        keys
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlScheme {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub origin: SchemeOrigin,
    #[serde(default)]
    pub bookmarked: bool,
    #[serde(default = "default_layout")]
    pub keyboard_layout: String,
    #[serde(default = "default_opacity")]
    pub overlay_opacity: f32,
    #[serde(default)]
    pub controls: Vec<ControlItem>,
}

fn default_layout() -> String {
    "en-US".to_string()
}

fn default_opacity() -> f32 {
    0.65
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ControlSchemeFile {
    pub schema_version: u32,
    pub package_id: String,
    #[serde(default)]
    pub unmapped_key_policy: UnmappedKeyPolicy,
    pub active_scheme_id: String,
    pub schemes: Vec<ControlScheme>,
    #[serde(default)]
    pub gamepad_settings: GamepadSettings,
}

impl ControlSchemeFile {
    pub fn active_scheme(&self) -> Option<&ControlScheme> {
        self.schemes.iter().find(|s| s.id == self.active_scheme_id)
    }

    pub fn validate(&self) -> Result<(), KeymapError> {
        if self.schema_version < 1 || self.schema_version > SCHEMA_VERSION {
            return Err(KeymapError::UnsupportedSchemaVersion(self.schema_version));
        }
        if self.schemes.is_empty() {
            return Err(KeymapError::EmptySchemes);
        }

        let gp = &self.gamepad_settings;
        if !gp.inner_deadzone.is_finite()
            || !gp.outer_deadzone.is_finite()
            || gp.inner_deadzone < 0.0
            || gp.inner_deadzone >= gp.outer_deadzone
            || gp.outer_deadzone > 1.0
        {
            return Err(KeymapError::InvalidParameter {
                scheme: self.active_scheme_id.clone(),
                control: "gamepad_settings".to_string(),
                field: "deadzone",
                reason: "must satisfy 0.0 <= inner_deadzone < outer_deadzone <= 1.0".to_string(),
            });
        }
        if !gp.response_curve_gamma.is_finite() || !(0.5..=4.0).contains(&gp.response_curve_gamma) {
            return Err(KeymapError::InvalidParameter {
                scheme: self.active_scheme_id.clone(),
                control: "gamepad_settings".to_string(),
                field: "response_curve_gamma",
                reason: "must be in range 0.5..=4.0".to_string(),
            });
        }

        let mut scheme_ids = HashSet::new();
        let mut bookmarked = 0usize;
        for scheme in &self.schemes {
            if scheme.id.trim().is_empty() || !scheme_ids.insert(scheme.id.as_str()) {
                return Err(KeymapError::DuplicateSchemeId(scheme.id.clone()));
            }
            if scheme.bookmarked {
                bookmarked += 1;
            }
            validate_scheme(scheme)?;
        }

        if bookmarked > MAX_BOOKMARKED_SCHEMES {
            return Err(KeymapError::TooManyBookmarks {
                count: bookmarked,
                max: MAX_BOOKMARKED_SCHEMES,
            });
        }

        if !scheme_ids.contains(self.active_scheme_id.as_str()) {
            return Err(KeymapError::MissingActiveScheme(
                self.active_scheme_id.clone(),
            ));
        }

        Ok(())
    }
}

pub fn validate_scheme(scheme: &ControlScheme) -> Result<(), KeymapError> {
    if !scheme.overlay_opacity.is_finite() || !(0.0..=1.0).contains(&scheme.overlay_opacity) {
        return Err(KeymapError::InvalidOpacity {
            scheme: scheme.id.clone(),
            value: scheme.overlay_opacity,
        });
    }

    let mut ids = HashSet::new();
    for item in &scheme.controls {
        if item.id.trim().is_empty() || !ids.insert(item.id.as_str()) {
            return Err(KeymapError::InvalidControlId {
                scheme: scheme.id.clone(),
                control: item.id.clone(),
            });
        }
        validate_control(scheme, item)?;
    }
    Ok(())
}

fn check_point(scheme: &str, control: &str, p: Point2D) -> Result<(), KeymapError> {
    if !p.is_valid_normalized() {
        return Err(KeymapError::OutOfBoundsCoordinate {
            scheme: scheme.to_string(),
            control: control.to_string(),
            x: p.x,
            y: p.y,
        });
    }
    Ok(())
}

fn check_positive(
    scheme: &str,
    control: &str,
    field: &'static str,
    val: f32,
    max: f32,
) -> Result<(), KeymapError> {
    if !val.is_finite() || val <= 0.0 || val > max {
        return Err(KeymapError::InvalidParameter {
            scheme: scheme.to_string(),
            control: control.to_string(),
            field,
            reason: format!("expected (0.0, {max}], got {val}"),
        });
    }
    Ok(())
}

fn validate_control(scheme: &ControlScheme, item: &ControlItem) -> Result<(), KeymapError> {
    let s = scheme.id.as_str();
    let c = item.id.as_str();
    match &item.kind {
        ControlKind::Tap { anchor, .. } => check_point(s, c, *anchor),
        ControlKind::RepeatedTap {
            anchor,
            count,
            delay_ms,
            ..
        } => {
            check_point(s, c, *anchor)?;
            if *count < 1 {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "count",
                    reason: "must be >= 1".to_string(),
                });
            }
            if *delay_ms < 1 {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "delay_ms",
                    reason: "must be >= 1".to_string(),
                });
            }
            Ok(())
        }
        ControlKind::DPad {
            center,
            radius,
            speed,
            deadzone_radius,
            ..
        } => {
            check_point(s, c, *center)?;
            check_positive(s, c, "radius", *radius, 60.0)?;
            check_positive(s, c, "speed", *speed, 5000.0)?;
            if !deadzone_radius.is_finite() || *deadzone_radius < 0.0 || *deadzone_radius >= *radius
            {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "deadzone_radius",
                    reason: "must be >= 0 and < radius".to_string(),
                });
            }
            Ok(())
        }
        ControlKind::AimPanShoot {
            anchor,
            sensitivity_x,
            sensitivity_ratio_y,
            recenter,
            fire,
            free_look,
            ads_modifier,
            gamepad_sensitivity,
            ..
        } => {
            check_point(s, c, *anchor)?;
            check_positive(s, c, "sensitivity_x", *sensitivity_x, 10.0)?;
            check_positive(s, c, "sensitivity_ratio_y", *sensitivity_ratio_y, 5.0)?;
            check_positive(s, c, "gamepad_sensitivity", *gamepad_sensitivity, 10.0)?;
            if !recenter.edge_margin_pct.is_finite()
                || !(0.0..=40.0).contains(&recenter.edge_margin_pct)
            {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "recenter.edge_margin_pct",
                    reason: "must be in 0.0..=40.0".to_string(),
                });
            }
            if let Some(f) = fire {
                if let Some(p) = f.anchor {
                    check_point(s, c, p)?;
                }
            }
            if let Some(fl) = free_look {
                if let Some(p) = fl.anchor {
                    check_point(s, c, p)?;
                }
            }
            if let Some(ads) = ads_modifier {
                check_positive(
                    s,
                    c,
                    "ads_modifier.sensitivity_multiplier",
                    ads.sensitivity_multiplier,
                    5.0,
                )?;
            }
            Ok(())
        }
        ControlKind::FreeLook {
            anchor,
            sensitivity,
            speed,
            ..
        } => {
            check_point(s, c, *anchor)?;
            check_positive(s, c, "sensitivity", *sensitivity, 10.0)?;
            check_positive(s, c, "speed", *speed, 5000.0)
        }
        ControlKind::Swipe {
            start, end, speed, ..
        } => {
            check_point(s, c, *start)?;
            if !end.is_valid_swipe_end() {
                return Err(KeymapError::OutOfBoundsCoordinate {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    x: end.x,
                    y: end.y,
                });
            }
            check_positive(s, c, "speed", *speed, 5000.0)
        }
        ControlKind::Zoom {
            center,
            spread_a,
            spread_b,
            speed,
            amplitude,
            ..
        } => {
            check_point(s, c, *center)?;
            check_point(s, c, *spread_a)?;
            check_point(s, c, *spread_b)?;
            check_positive(s, c, "speed", *speed, 10.0)?;
            check_positive(s, c, "amplitude", *amplitude, 100.0)
        }
        ControlKind::MobaDPad {
            center,
            radius,
            hero_origin,
            dpad_speed,
            hero_speed,
            ..
        } => {
            check_point(s, c, *center)?;
            check_point(s, c, *hero_origin)?;
            check_positive(s, c, "radius", *radius, 60.0)?;
            check_positive(s, c, "dpad_speed", *dpad_speed, 5000.0)?;
            check_positive(s, c, "hero_speed", *hero_speed, 5000.0)
        }
        ControlKind::MobaSkillPad {
            anchor,
            hero_origin,
            radius,
            deadzone_radius,
            y_axis_ratio,
            cancel,
            ..
        } => {
            check_point(s, c, *anchor)?;
            if let Some(ho) = hero_origin {
                check_point(s, c, *ho)?;
            }
            check_positive(s, c, "radius", *radius, 60.0)?;
            if !deadzone_radius.is_finite() || *deadzone_radius < 0.0 || *deadzone_radius > *radius
            {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "deadzone_radius",
                    reason: "must be in 0.0..=radius".to_string(),
                });
            }
            if !y_axis_ratio.is_finite() || !(0.0..=5.0).contains(y_axis_ratio) {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "y_axis_ratio",
                    reason: "must be in 0.0..=5.0".to_string(),
                });
            }
            if let Some(cn) = cancel {
                if let Some(p) = cn.anchor {
                    check_point(s, c, p)?;
                }
            }
            Ok(())
        }
        ControlKind::Rotate {
            center,
            radius,
            speed,
            ..
        } => {
            check_point(s, c, *center)?;
            check_positive(s, c, "radius", *radius, 60.0)?;
            check_positive(s, c, "speed", *speed, 1080.0)
        }
        ControlKind::EdgeScroll {
            center,
            velocity_x,
            velocity_y,
            margin_x_pct,
            margin_y_pct,
            speed_up_factor,
            ..
        } => {
            check_point(s, c, *center)?;
            check_positive(s, c, "velocity_x", *velocity_x, 5000.0)?;
            check_positive(s, c, "velocity_y", *velocity_y, 5000.0)?;
            check_positive(s, c, "margin_x_pct", *margin_x_pct, 25.0)?;
            check_positive(s, c, "margin_y_pct", *margin_y_pct, 25.0)?;
            if !speed_up_factor.is_finite() || *speed_up_factor < 1.0 {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "speed_up_factor",
                    reason: "must be >= 1.0".to_string(),
                });
            }
            Ok(())
        }
        ControlKind::Scroll {
            anchor,
            speed,
            amplitude,
            ..
        } => {
            check_point(s, c, *anchor)?;
            check_positive(s, c, "speed", *speed, 5000.0)?;
            check_positive(s, c, "amplitude", *amplitude, 100.0)
        }
        ControlKind::Tilt {
            anchor,
            radius,
            max_angle_deg,
            speed,
            ..
        } => {
            check_point(s, c, *anchor)?;
            check_positive(s, c, "radius", *radius, 60.0)?;
            check_positive(s, c, "max_angle_deg", *max_angle_deg, 90.0)?;
            check_positive(s, c, "speed", *speed, 1000.0)
        }
        ControlKind::Script {
            anchor,
            on_press,
            on_release,
            ..
        } => {
            check_point(s, c, *anchor)?;
            validate_script_lines(s, c, on_press)?;
            validate_script_lines(s, c, on_release)
        }
        ControlKind::GamepadBinding {
            anchor,
            controller_slot,
            radius,
            axis_sensitivity,
            ..
        } => {
            check_point(s, c, *anchor)?;
            if *controller_slot >= 4 {
                return Err(KeymapError::InvalidParameter {
                    scheme: s.to_string(),
                    control: c.to_string(),
                    field: "controller_slot",
                    reason: "must be in 0..=3".to_string(),
                });
            }
            check_positive(s, c, "radius", *radius, 60.0)?;
            check_positive(s, c, "axis_sensitivity", *axis_sensitivity, 10.0)
        }
    }
}

pub fn validate_script_lines(
    scheme: &str,
    control: &str,
    lines: &[String],
) -> Result<(), KeymapError> {
    let mut loop_depth = 0usize;
    for (idx, raw) in lines.iter().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let cmd = parts[0].to_ascii_lowercase();
        let args = &parts[1..];
        let syntax_err = |reason: &str| KeymapError::ScriptSyntax {
            scheme: scheme.to_string(),
            control: control.to_string(),
            line: line_no,
            reason: reason.to_string(),
        };

        match cmd.as_str() {
            "wait" => {
                if args.len() != 1 || args[0].parse::<u64>().is_err() {
                    return Err(syntax_err("wait requires one integer ms argument"));
                }
            }
            "tap" => {
                if args.first().is_some_and(|a| {
                    a.eq_ignore_ascii_case("anchor") || a.eq_ignore_ascii_case("self")
                }) {
                    if args.len() > 2 {
                        return Err(syntax_err("tap anchor accepts at most one integer hold_ms"));
                    }
                    if args.len() == 2 && args[1].parse::<u64>().is_err() {
                        return Err(syntax_err("tap hold_ms must be an integer"));
                    }
                } else {
                    if args.len() < 2 {
                        return Err(syntax_err("tap requires <x> <y> [...] arguments"));
                    }
                    let coords = if args.len() % 2 == 1 {
                        &args[..args.len() - 1]
                    } else {
                        args
                    };
                    for a in coords {
                        if a.parse::<f32>().map(|v| !v.is_finite()).unwrap_or(true) {
                            return Err(syntax_err("tap coordinate must be a finite number"));
                        }
                    }
                    if args.len() % 2 == 1 && args[args.len() - 1].parse::<u64>().is_err() {
                        return Err(syntax_err("tap hold_ms must be an integer"));
                    }
                }
            }
            "swipe" => {
                if args.len() < 5 || args.len().is_multiple_of(2) {
                    return Err(syntax_err(
                        "swipe requires pairs of <x> <y> followed by <duration_ms>",
                    ));
                }
                for a in &args[..args.len() - 1] {
                    if a.parse::<f32>().map(|v| !v.is_finite()).unwrap_or(true) {
                        return Err(syntax_err("swipe coordinate must be a finite number"));
                    }
                }
                if args[args.len() - 1].parse::<u64>().is_err() {
                    return Err(syntax_err("swipe duration_ms must be an integer"));
                }
            }
            "touch" => {
                if args.len() < 3 {
                    return Err(syntax_err("touch requires <slot> <x> <y>"));
                }
            }
            "dtouch" => {
                if args.len() != 4 {
                    return Err(syntax_err("dtouch requires 4 coordinate expressions"));
                }
            }
            "mousedown" | "mouseup" | "mousemove" => {
                if args.len() != 2
                    || args[0].parse::<f32>().is_err()
                    || args[1].parse::<f32>().is_err()
                {
                    return Err(syntax_err("mouse command requires numeric <x> <y>"));
                }
            }
            "mousewheel" => {
                if args.len() != 1 || args[0].parse::<i32>().is_err() {
                    return Err(syntax_err("mousewheel requires one integer delta"));
                }
            }
            "keydown" | "keyup" | "keydown2" | "keyup2" => {
                if args.is_empty() {
                    return Err(syntax_err("key command requires a key name"));
                }
            }
            "text" => {
                if args.is_empty() {
                    return Err(syntax_err("text requires a payload"));
                }
            }
            "loop" => {
                if args.len() > 1 {
                    return Err(syntax_err("loop accepts at most one integer count"));
                }
                if let Some(cnt) = args.first() {
                    if cnt.parse::<u32>().map(|n| n == 0).unwrap_or(true) {
                        return Err(syntax_err("loop count must be a positive integer"));
                    }
                }
                loop_depth += 1;
                if loop_depth > MAX_SCRIPT_LOOP_DEPTH {
                    return Err(syntax_err("loop nesting exceeds maximum depth of 4"));
                }
            }
            "loopend" => {
                if loop_depth == 0 {
                    return Err(syntax_err("unmatched loopend"));
                }
                loop_depth -= 1;
            }
            "abort" | "onrelease" | "onmousemove" | "onkeypressed" | "entershoot" | "exitshoot"
            | "toggleshoot" => {}
            "togglecursor" => {
                if !args.is_empty() {
                    if args.len() != 4 {
                        return Err(syntax_err(
                            "toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2",
                        ));
                    }
                    let mut coords = [0.0f32; 4];
                    for (slot, raw) in coords.iter_mut().zip(args.iter()) {
                        let val = raw.parse::<f32>().ok().filter(|v| v.is_finite() && (0.0..=100.0).contains(v));
                        *slot = val.ok_or_else(|| {
                            syntax_err(
                                "toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2",
                            )
                        })?;
                    }
                    if !(coords[0] < coords[2] && coords[1] < coords[3]) {
                        return Err(syntax_err(
                            "toggleCursor accepts either no args or <x1> <y1> <x2> <y2> in 0..=100 with x1 < x2 and y1 < y2",
                        ));
                    }
                }
            }
            _ => return Err(syntax_err("unknown script command")),
        }
    }

    if loop_depth != 0 {
        return Err(KeymapError::ScriptSyntax {
            scheme: scheme.to_string(),
            control: control.to_string(),
            line: lines.len(),
            reason: "unclosed loop block".to_string(),
        });
    }
    Ok(())
}

/// Returns keys bound to more than one control in the same scheme for non-blocking amber warnings.
pub fn find_duplicate_keys(scheme: &ControlScheme) -> Vec<(String, Vec<String>)> {
    let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for item in &scheme.controls {
        for key in item.bound_keys() {
            let norm = key.trim().to_ascii_lowercase();
            if norm.is_empty() {
                continue;
            }
            let entry = map.entry(norm).or_default();
            if !entry.contains(&item.id) {
                entry.push(item.id.clone());
            }
        }
    }
    map.into_iter().filter(|(_, ids)| ids.len() > 1).collect()
}

pub fn builtin_profiles() -> Vec<(&'static str, &'static str)> {
    vec![
        ("default", DEFAULT_PROFILE_JSON),
        ("com.supercell.brawlstars", BRAWLSTARS_PROFILE_JSON),
        ("com.fingersoft.hcr2", HCR2_PROFILE_JSON),
        ("com.axlebolt.standoff2", STANDOFF2_PROFILE_JSON),
        ("com.kiloo.subwaysurf", SUBWAYSURF_PROFILE_JSON),
        ("org.supertuxkart.stk", STK_PROFILE_JSON),
        ("preset.fps_shooter", PRESET_FPS_JSON),
        ("preset.moba_arena", PRESET_MOBA_JSON),
        ("preset.racing_pedals", PRESET_RACING_PEDALS_JSON),
        ("preset.racing_steer", PRESET_RACING_STEER_JSON),
        ("preset.runner_swipe", PRESET_RUNNER_SWIPE_JSON),
    ]
}

pub fn builtin_preset_catalog() -> &'static [(&'static str, &'static str, &'static str)] {
    &[
        ("com.supercell.brawlstars", "Brawl Stars (MOBA)", "Brawl Stars (MOBA)"),
        ("com.fingersoft.hcr2", "Hill Climb Racing 2", "Hill Climb Racing 2"),
        ("com.axlebolt.standoff2", "Standoff 2 (FPS)", "Standoff 2 (FPS)"),
        ("com.kiloo.subwaysurf", "Subway Surfers", "Subway Surfers"),
        ("org.supertuxkart.stk", "SuperTuxKart", "SuperTuxKart"),
        ("preset.fps_shooter", "FPS / Tactical Shooter", "Шутер от первого лица"),
        ("preset.moba_arena", "MOBA / Arena", "MOBA / Арена"),
        ("preset.racing_pedals", "2D Racing / Pedals", "2D-гонки / Педали"),
        ("preset.racing_steer", "3D Racing / Steering", "3D-гонки / Руль"),
        ("preset.runner_swipe", "Endless Runner / Swipes", "Раннер / Свайпы"),
        ("default", "Default", "По умолчанию"),
    ]
}

pub fn default_preset_catalog_index(package_id: &str, active_scheme_id: &str) -> usize {
    let catalog = builtin_preset_catalog();
    if let Some(idx) = catalog.iter().position(|(pkg, _, _)| *pkg == package_id) {
        return idx;
    }
    if active_scheme_id.starts_with("preset_") {
        if let Some(idx) = catalog
            .iter()
            .position(|(pkg, _, _)| format!("preset_{}", pkg.replace('.', "_")) == active_scheme_id)
        {
            return idx;
        }
    }
    catalog
        .iter()
        .position(|(pkg, _, _)| *pkg == "default")
        .unwrap_or(0)
}

pub fn load_builtin_profile(package_id: &str) -> Option<Result<ControlSchemeFile, KeymapError>> {
    builtin_profiles()
        .into_iter()
        .find(|(pkg, _)| *pkg == package_id)
        .map(|(_, json)| {
            let file: ControlSchemeFile = serde_json::from_str(json)?;
            file.validate()?;
            Ok(file)
        })
}

/// Returns `true` for Android Home launchers, system UI, settings, stores, and empty/default ids
/// where game keymapper controls must stay hidden and input must pass straight through.
pub fn is_system_or_launcher_package(package_id: &str) -> bool {
    let trimmed = package_id.trim();
    trimmed.is_empty()
        || matches!(
            trimmed,
            "default"
                | "com.android.launcher3"
                | "org.lineageos.trebuchet"
                | "com.android.systemui"
                | "com.android.settings"
                | "com.android.vending"
                | "com.google.android.apps.nexuslauncher"
                | "com.android.packageinstaller"
                | "com.android.permissioncontroller"
                | "com.aurora.store"
                | "com.blissos.launcher"
                | "com.farmerbb.taskbar"
        )
}

/// Returns an empty passthrough control scheme used whenever no app-specific profile is active.
pub fn empty_passthrough_scheme_file(package_id: &str) -> ControlSchemeFile {
    ControlSchemeFile {
        schema_version: SCHEMA_VERSION,
        package_id: package_id.to_string(),
        unmapped_key_policy: UnmappedKeyPolicy::Forward,
        active_scheme_id: "empty".to_string(),
        schemes: vec![ControlScheme {
            id: "empty".to_string(),
            name: "Passthrough".to_string(),
            origin: SchemeOrigin::Builtin,
            bookmarked: false,
            keyboard_layout: "en-US".to_string(),
            overlay_opacity: 0.65,
            controls: Vec::new(),
        }],
        gamepad_settings: GamepadSettings::default(),
    }
}

pub fn default_profile_fallback(package_id: &str) -> ControlSchemeFile {
    match serde_json::from_str::<ControlSchemeFile>(DEFAULT_PROFILE_JSON) {
        Ok(mut file) => {
            file.package_id = package_id.to_string();
            file
        }
        Err(_) => ControlSchemeFile {
            schema_version: SCHEMA_VERSION,
            package_id: package_id.to_string(),
            unmapped_key_policy: UnmappedKeyPolicy::Forward,
            active_scheme_id: "default".to_string(),
            schemes: vec![ControlScheme {
                id: "default".to_string(),
                name: "Default".to_string(),
                origin: SchemeOrigin::User,
                bookmarked: false,
                keyboard_layout: "en-US".to_string(),
                overlay_opacity: 0.65,
                controls: Vec::new(),
            }],
            gamepad_settings: GamepadSettings::default(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn all_embedded_profiles_parse_and_validate() {
        let profiles = builtin_profiles();
        assert_eq!(profiles.len(), 11);
        for (pkg, json) in profiles {
            let parsed: ControlSchemeFile =
                serde_json::from_str(json).unwrap_or_else(|e| panic!("{pkg} failed parse: {e}"));
            assert_eq!(parsed.package_id, pkg);
            parsed
                .validate()
                .unwrap_or_else(|e| panic!("{pkg} failed validate: {e}"));
            assert!(parsed.active_scheme().is_some());
        }
    }

    #[test]
    fn rejects_invalid_coords_and_script_errors() {
        let mut file = default_profile_fallback("example.test");
        file.schemes[0].controls.push(ControlItem {
            id: "bad_tap".to_string(),
            category: "general".to_string(),
            label: LocalizedText::new("Bad", "Плохо"),
            overlay: OverlayConfig::default(),
            exclusive: ExclusiveConfig::default(),
            note: None,
            kind: ControlKind::Tap {
                anchor: Point2D::new(120.0, 50.0),
                keys: vec!["X".to_string()],
            },
        });
        assert!(file.validate().is_err());

        assert!(validate_script_lines(
            "default",
            "s1",
            &[
                "# comment".to_string(),
                "tap 50.0 50.0".to_string(),
                "wait 100".to_string(),
                "loop 3".to_string(),
                "swipe 20 80 80 80 200".to_string(),
                "loopend".to_string(),
            ]
        )
        .is_ok());

        assert!(validate_script_lines("default", "s1", &["loopend".to_string()]).is_err());
        assert!(validate_script_lines("default", "s1", &["loop 2".to_string()]).is_err());
        assert!(validate_script_lines("default", "s1", &["bogus 1".to_string()]).is_err());

        assert!(validate_script_lines("default", "s1", &["toggleCursor".to_string()]).is_ok());
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor 88 0 100 16".to_string()])
                .is_ok()
        );
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor 1 2".to_string()]).is_err()
        );
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor 90 0 80 16".to_string()])
                .is_err()
        );
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor -1 0 100 16".to_string()])
                .is_err()
        );
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor 88 0 101 16".to_string()])
                .is_err()
        );
        assert!(
            validate_script_lines("default", "s1", &["toggleCursor 88 20 100 20".to_string()])
                .is_err()
        );
    }

    #[test]
    fn default_preset_catalog_index_matches_package_and_falls_back_to_default() {
        let catalog = builtin_preset_catalog();
        assert_eq!(catalog[0].0, "com.supercell.brawlstars");
        assert_eq!(catalog[2].0, "com.axlebolt.standoff2");
        assert_eq!(catalog[10].0, "default");

        assert_eq!(
            default_preset_catalog_index("com.axlebolt.standoff2", "default"),
            2
        );
        assert_eq!(
            default_preset_catalog_index("com.supercell.brawlstars", "default"),
            0
        );
        assert_eq!(
            default_preset_catalog_index("com.unknown.game", "preset_com_axlebolt_standoff2"),
            2
        );
        assert_eq!(
            default_preset_catalog_index("com.unknown.game", "empty"),
            10
        );
        assert_eq!(
            default_preset_catalog_index("com.android.launcher3", "empty"),
            10
        );
    }

    #[test]
    fn duplicate_keys_are_detected() {
        let file = load_builtin_profile("org.supertuxkart.stk")
            .expect("profile exists")
            .expect("profile valid");
        let scheme = file.active_scheme().expect("active scheme");
        // No accidental duplicate keys in STK profile
        assert!(find_duplicate_keys(scheme).is_empty());

        let mut dup = scheme.clone();
        dup.controls.push(ControlItem {
            id: "extra".to_string(),
            category: "general".to_string(),
            label: LocalizedText::default(),
            overlay: OverlayConfig::default(),
            exclusive: ExclusiveConfig::default(),
            note: None,
            kind: ControlKind::Tap {
                anchor: Point2D::new(50.0, 50.0),
                keys: vec!["space".to_string()],
            },
        });
        let dups = find_duplicate_keys(&dup);
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].0, "space");
    }

    #[test]
    fn svg_assets_exist_and_are_valid_xml() {
        let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let icons_dir = manifest_dir.join("../../assets/icons");
        let required = [
            "qemuplay.svg",
            "fullscreen.svg",
            "fullscreen-exit.svg",
            "volume.svg",
            "volume-mute.svg",
            "lock-cursor.svg",
            "overlay.svg",
            "overlay-off.svg",
            "controls-editor.svg",
            "controls-switch.svg",
            "gamepad.svg",
            "macro.svg",
            "screenshot.svg",
            "record.svg",
            "media-folder.svg",
            "multi-instance.svg",
            "location.svg",
            "shake.svg",
            "rotate.svg",
            "sync.svg",
            "guide.svg",
            "settings.svg",
            "nav-back.svg",
            "nav-home.svg",
            "bell.svg",
            "menu.svg",
            "win-min.svg",
            "win-max.svg",
            "win-restore.svg",
            "win-close.svg",
            "sidebar-collapse.svg",
            "sidebar-expand.svg",
            "more.svg",
            "tab-home.svg",
            "plus.svg",
            "trash.svg",
            "folder.svg",
            "play.svg",
            "pause.svg",
            "stop.svg",
            "download.svg",
            "upload.svg",
            "search.svg",
            "check.svg",
            "warning.svg",
            "error.svg",
            "info.svg",
            "pin.svg",
            "copy.svg",
            "edit.svg",
            "reset.svg",
            "nav-recent.svg",
            "controls-switch-off.svg",
        ];

        for name in required {
            let path = icons_dir.join(name);
            assert!(path.is_file(), "missing icon: {}", path.display());
            let xml = std::fs::read_to_string(&path).expect("read svg");
            let doc = roxmltree::Document::parse(&xml)
                .unwrap_or_else(|e| panic!("invalid SVG XML in {name}: {e}"));
            assert_eq!(doc.root_element().tag_name().name(), "svg");
            let expected_vb = if name == "qemuplay.svg" {
                "0 0 512 512"
            } else {
                "0 0 24 24"
            };
            assert_eq!(doc.root_element().attribute("viewBox"), Some(expected_vb));
        }
    }
}
