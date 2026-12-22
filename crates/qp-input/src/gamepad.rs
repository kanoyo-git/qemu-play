//! Real `gilrs` controller polling wrapper supporting up to 4 concurrent controllers,
//! mapped vs native passthrough modes, radial deadzone, and gamma response curve.

use gilrs::{Axis, Button, EventType, GamepadId, Gilrs};
use qp_core::keymap::{GamepadMode, GamepadSettings, GamepadStick};
use serde::{Deserialize, Serialize};

use crate::sink::HostInputEvent;

pub const MAX_CONTROLLERS: usize = 4;
const DIGITAL_STICK_ON: f32 = 0.55;
const DIGITAL_STICK_OFF: f32 = 0.40;
const TRIGGER_PRESS_THRESHOLD: f32 = 0.30;
const TRIGGER_RELEASE_THRESHOLD: f32 = 0.20;

/// Runtime configuration for gamepad polling and analog shaping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GamepadConfig {
    pub enabled: bool,
    pub mode: GamepadMode,
    pub inner_deadzone: f32,
    pub outer_deadzone: f32,
    pub response_curve_gamma: f32,
}

impl Default for GamepadConfig {
    fn default() -> Self {
        Self::from_settings(&GamepadSettings::default())
    }
}

impl GamepadConfig {
    pub fn from_settings(settings: &GamepadSettings) -> Self {
        let inner = settings.inner_deadzone.clamp(0.0, 0.90);
        let outer = settings.outer_deadzone.clamp(inner + 0.01, 1.0);
        Self {
            enabled: settings.detection_enabled,
            mode: settings.mode,
            inner_deadzone: inner,
            outer_deadzone: outer,
            response_curve_gamma: settings.response_curve_gamma.clamp(0.5, 4.0),
        }
    }
}

/// Raw controller event emitted in native passthrough mode when bypassing mapped bindings.
#[derive(Debug, Clone, PartialEq)]
pub enum NativeGamepadEvent {
    Button {
        slot: u8,
        token: &'static str,
        down: bool,
    },
    Axis {
        slot: u8,
        stick: GamepadStick,
        x: f32,
        y: f32,
    },
    Trigger {
        slot: u8,
        is_right: bool,
        value: f32,
    },
}

/// Output produced by polling `gilrs`.
#[derive(Debug, Clone, PartialEq)]
pub enum GamepadPollEvent {
    Connected {
        slot: u8,
        name: String,
    },
    Disconnected {
        slot: u8,
        name: String,
    },
    MappedKey {
        event: HostInputEvent,
    },
    AxisVector {
        slot: u8,
        stick: GamepadStick,
        x: f32,
        y: f32,
    },
    Native(NativeGamepadEvent),
}

#[derive(Debug, Clone, Copy, Default)]
struct StickState {
    raw_x: f32,
    raw_y: f32,
    shaped_x: f32,
    shaped_y: f32,
    up: bool,
    down: bool,
    left: bool,
    right: bool,
}

#[derive(Debug, Clone, Default)]
struct SlotState {
    id: Option<GamepadId>,
    name: String,
    left_stick: StickState,
    right_stick: StickState,
    left_trigger: bool,
    right_trigger: bool,
}

/// Applies inner/outer deadzone and gamma response curve to a scalar axis value in `[-1.0, 1.0]`.
pub fn apply_deadzone_and_curve(raw: f32, inner: f32, outer: f32, gamma: f32) -> f32 {
    if !raw.is_finite() {
        return 0.0;
    }
    let sign = raw.signum();
    let mag = raw.abs().min(1.0);
    let inner_c = inner.clamp(0.0, 0.95);
    let outer_c = outer.clamp(inner_c + 0.01, 1.0);
    if mag <= inner_c {
        return 0.0;
    }
    let normalized = ((mag - inner_c) / (outer_c - inner_c)).clamp(0.0, 1.0);
    let curved = normalized.powf(gamma.clamp(0.5, 4.0));
    sign * curved
}

/// Applies radial inner/outer deadzone and gamma response curve to a 2D analog stick vector.
pub fn apply_stick_deadzone(x: f32, y: f32, inner: f32, outer: f32, gamma: f32) -> (f32, f32) {
    if !x.is_finite() || !y.is_finite() {
        return (0.0, 0.0);
    }
    let mag = (x * x + y * y).sqrt();
    let inner_c = inner.clamp(0.0, 0.95);
    let outer_c = outer.clamp(inner_c + 0.01, 1.0);
    if mag <= inner_c || mag < f32::EPSILON {
        return (0.0, 0.0);
    }
    let normalized = ((mag - inner_c) / (outer_c - inner_c)).clamp(0.0, 1.0);
    let scaled = normalized.powf(gamma.clamp(0.5, 4.0));
    let factor = scaled / mag;
    (
        (x * factor).clamp(-1.0, 1.0),
        (y * factor).clamp(-1.0, 1.0),
    )
}

/// Maps a `gilrs::Button` to its canonical short button name (`"a"`, `"dpad_up"`, ...).
pub fn button_short_name(button: Button) -> Option<&'static str> {
    match button {
        Button::South => Some("a"),
        Button::East => Some("b"),
        Button::West => Some("x"),
        Button::North => Some("y"),
        Button::LeftTrigger => Some("lb"),
        Button::RightTrigger => Some("rb"),
        Button::LeftTrigger2 => Some("lt"),
        Button::RightTrigger2 => Some("rt"),
        Button::LeftThumb => Some("l3"),
        Button::RightThumb => Some("r3"),
        Button::Start => Some("start"),
        Button::Select => Some("back"),
        Button::Mode => Some("mode"),
        Button::DPadUp => Some("dpad_up"),
        Button::DPadDown => Some("dpad_down"),
        Button::DPadLeft => Some("dpad_left"),
        Button::DPadRight => Some("dpad_right"),
        Button::C => Some("c"),
        Button::Z => Some("z"),
        Button::Unknown => None,
    }
}

/// Formats a canonical mapped binding token for a controller slot and button short name.
pub fn format_gamepad_token(slot: u8, short_name: &str) -> String {
    if slot == 0 {
        format!("gamepad:{short_name}")
    } else {
        format!("gamepad{slot}:{short_name}")
    }
}

/// Wraps `gilrs::Gilrs` with graceful degradation when the host exposes no controller devices.
pub struct GamepadPoller {
    gilrs: Option<Gilrs>,
    config: GamepadConfig,
    slots: [SlotState; MAX_CONTROLLERS],
    init_error: Option<String>,
}

impl GamepadPoller {
    pub fn new(config: GamepadConfig) -> Self {
        if !config.enabled {
            return Self {
                gilrs: None,
                config,
                slots: std::array::from_fn(|_| SlotState::default()),
                init_error: None,
            };
        }
        Self::init_with_backend(config)
    }

    pub fn disabled() -> Self {
        Self::new(GamepadConfig {
            enabled: false,
            ..GamepadConfig::default()
        })
    }

    fn init_with_backend(config: GamepadConfig) -> Self {
        let mut slots: [SlotState; MAX_CONTROLLERS] = std::array::from_fn(|_| SlotState::default());
        match Gilrs::new() {
            Ok(gilrs) => {
                for (id, gp) in gilrs.gamepads() {
                    if let Some(slot) = slots.iter_mut().find(|s| s.id.is_none()) {
                        slot.id = Some(id);
                        slot.name = gp.name().to_string();
                        tracing::info!(controller = %slot.name, "gamepad detected");
                    } else {
                        tracing::debug!(
                            controller = %gp.name(),
                            max = MAX_CONTROLLERS,
                            "ignoring extra controller beyond slot cap"
                        );
                    }
                }
                Self {
                    gilrs: Some(gilrs),
                    config,
                    slots,
                    init_error: None,
                }
            }
            Err(err) => {
                tracing::warn!(?err, "gamepad subsystem unavailable; continuing without controllers");
                Self {
                    gilrs: None,
                    config,
                    slots,
                    init_error: Some(err.to_string()),
                }
            }
        }
    }

    pub fn is_available(&self) -> bool {
        self.gilrs.is_some() && self.config.enabled
    }

    pub fn init_error(&self) -> Option<&str> {
        self.init_error.as_deref()
    }

    pub fn config(&self) -> &GamepadConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: GamepadConfig) {
        let was_enabled = self.config.enabled;
        self.config = config;
        if self.config.enabled && !was_enabled && self.gilrs.is_none() {
            *self = Self::init_with_backend(self.config.clone());
        } else if !self.config.enabled {
            self.gilrs = None;
            for slot in &mut self.slots {
                *slot = SlotState::default();
            }
        }
    }

    pub fn has_connected_controllers(&self) -> bool {
        self.slots.iter().any(|s| s.id.is_some())
    }

    pub fn connected_controllers(&self) -> Vec<(u8, String)> {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(idx, s)| s.id.map(|_| (idx as u8, s.name.clone())))
            .collect()
    }

    /// Drains all pending `gilrs` events without blocking.
    pub fn poll(&mut self, out: &mut Vec<GamepadPollEvent>) {
        if !self.config.enabled {
            return;
        }
        let Some(mut gilrs) = self.gilrs.take() else {
            return;
        };

        while let Some(ev) = gilrs.next_event() {
            match ev.event {
                EventType::Connected => {
                    let name = gilrs.gamepad(ev.id).name().to_string();
                    if let Some(slot_idx) = self.assign_slot(ev.id, name.clone()) {
                        out.push(GamepadPollEvent::Connected {
                            slot: slot_idx,
                            name,
                        });
                    }
                }
                EventType::Disconnected => {
                    if let Some((slot_idx, name)) = self.release_slot(ev.id) {
                        out.push(GamepadPollEvent::Disconnected {
                            slot: slot_idx,
                            name,
                        });
                    }
                }
                EventType::ButtonPressed(btn, _) => {
                    self.handle_button(ev.id, btn, true, out);
                }
                EventType::ButtonReleased(btn, _) => {
                    self.handle_button(ev.id, btn, false, out);
                }
                EventType::AxisChanged(axis, value, _) => {
                    self.handle_axis(ev.id, axis, value, out);
                }
                EventType::ButtonChanged(btn, value, _) => {
                    if matches!(btn, Button::LeftTrigger2 | Button::RightTrigger2) {
                        self.handle_trigger_analog(
                            ev.id,
                            matches!(btn, Button::RightTrigger2),
                            value,
                            out,
                        );
                    }
                }
                EventType::ButtonRepeated(_, _) | EventType::Dropped => {}
            }
        }

        self.gilrs = Some(gilrs);
    }

    fn assign_slot(&mut self, id: GamepadId, name: String) -> Option<u8> {
        if let Some(idx) = self.slots.iter().position(|s| s.id == Some(id)) {
            return Some(idx as u8);
        }
        let idx = self.slots.iter().position(|s| s.id.is_none())?;
        self.slots[idx] = SlotState {
            id: Some(id),
            name,
            ..SlotState::default()
        };
        Some(idx as u8)
    }

    fn release_slot(&mut self, id: GamepadId) -> Option<(u8, String)> {
        let idx = self.slots.iter().position(|s| s.id == Some(id))?;
        let name = std::mem::take(&mut self.slots[idx].name);
        self.slots[idx] = SlotState::default();
        Some((idx as u8, name))
    }

    fn slot_index(&self, id: GamepadId) -> Option<u8> {
        self.slots
            .iter()
            .position(|s| s.id == Some(id))
            .map(|i| i as u8)
    }

    fn handle_button(
        &mut self,
        id: GamepadId,
        button: Button,
        down: bool,
        out: &mut Vec<GamepadPollEvent>,
    ) {
        let Some(slot) = self.slot_index(id) else {
            return;
        };
        let Some(short) = button_short_name(button) else {
            return;
        };

        if self.config.mode == GamepadMode::Native {
            out.push(GamepadPollEvent::Native(NativeGamepadEvent::Button {
                slot,
                token: short,
                down,
            }));
            return;
        }

        let token = format_gamepad_token(slot, short);
        let host_ev = if down {
            HostInputEvent::KeyDown {
                key: token,
                qcode: None,
            }
        } else {
            HostInputEvent::KeyUp {
                key: token,
                qcode: None,
            }
        };
        out.push(GamepadPollEvent::MappedKey { event: host_ev });
    }

    fn handle_trigger_analog(
        &mut self,
        id: GamepadId,
        is_right: bool,
        value: f32,
        out: &mut Vec<GamepadPollEvent>,
    ) {
        let Some(slot) = self.slot_index(id) else {
            return;
        };
        if self.config.mode == GamepadMode::Native {
            out.push(GamepadPollEvent::Native(NativeGamepadEvent::Trigger {
                slot,
                is_right,
                value: value.clamp(0.0, 1.0),
            }));
            return;
        }
        let state = &mut self.slots[slot as usize];
        let prev = if is_right {
            state.right_trigger
        } else {
            state.left_trigger
        };
        let next = if prev {
            value > TRIGGER_RELEASE_THRESHOLD
        } else {
            value > TRIGGER_PRESS_THRESHOLD
        };
        if next != prev {
            if is_right {
                state.right_trigger = next;
            } else {
                state.left_trigger = next;
            }
            let short = if is_right { "rt" } else { "lt" };
            let token = format_gamepad_token(slot, short);
            let host_ev = if next {
                HostInputEvent::KeyDown {
                    key: token,
                    qcode: None,
                }
            } else {
                HostInputEvent::KeyUp {
                    key: token,
                    qcode: None,
                }
            };
            out.push(GamepadPollEvent::MappedKey { event: host_ev });
        }
    }

    fn handle_axis(
        &mut self,
        id: GamepadId,
        axis: Axis,
        value: f32,
        out: &mut Vec<GamepadPollEvent>,
    ) {
        let Some(slot) = self.slot_index(id) else {
            return;
        };
        match axis {
            Axis::LeftZ => self.handle_trigger_analog(id, false, (value + 1.0) * 0.5, out),
            Axis::RightZ => self.handle_trigger_analog(id, true, (value + 1.0) * 0.5, out),
            Axis::DPadX => {
                let st = &mut self.slots[slot as usize];
                let want_left = value < -0.5;
                let want_right = value > 0.5;
                emit_digital_diff(slot, "dpad_left", &mut st.left_stick.left, want_left, &self.config, out);
                emit_digital_diff(slot, "dpad_right", &mut st.left_stick.right, want_right, &self.config, out);
            }
            Axis::DPadY => {
                let st = &mut self.slots[slot as usize];
                let want_up = value > 0.5;
                let want_down = value < -0.5;
                emit_digital_diff(slot, "dpad_up", &mut st.left_stick.up, want_up, &self.config, out);
                emit_digital_diff(slot, "dpad_down", &mut st.left_stick.down, want_down, &self.config, out);
            }
            Axis::LeftStickX | Axis::LeftStickY => {
                self.update_stick(slot, GamepadStick::LeftStick, matches!(axis, Axis::LeftStickX), value, out);
            }
            Axis::RightStickX | Axis::RightStickY => {
                self.update_stick(slot, GamepadStick::RightStick, matches!(axis, Axis::RightStickX), value, out);
            }
            Axis::Unknown => {}
        }
    }

    fn update_stick(
        &mut self,
        slot: u8,
        stick: GamepadStick,
        is_x: bool,
        value: f32,
        out: &mut Vec<GamepadPollEvent>,
    ) {
        let cfg = self.config.clone();
        let st = match stick {
            GamepadStick::LeftStick => &mut self.slots[slot as usize].left_stick,
            GamepadStick::RightStick => &mut self.slots[slot as usize].right_stick,
        };
        if is_x {
            st.raw_x = value.clamp(-1.0, 1.0);
        } else {
            // Invert gilrs Y (+1 up) into screen-space Y (+1 down).
            st.raw_y = (-value).clamp(-1.0, 1.0);
        }
        let (sx, sy) = apply_stick_deadzone(
            st.raw_x,
            st.raw_y,
            cfg.inner_deadzone,
            cfg.outer_deadzone,
            cfg.response_curve_gamma,
        );
        let changed = (sx - st.shaped_x).abs() > 0.002 || (sy - st.shaped_y).abs() > 0.002;
        st.shaped_x = sx;
        st.shaped_y = sy;

        if cfg.mode == GamepadMode::Native {
            if changed {
                out.push(GamepadPollEvent::Native(NativeGamepadEvent::Axis {
                    slot,
                    stick,
                    x: sx,
                    y: sy,
                }));
            }
            return;
        }

        if changed {
            out.push(GamepadPollEvent::AxisVector {
                slot,
                stick,
                x: sx,
                y: sy,
            });
        }

        let prefix = match stick {
            GamepadStick::LeftStick => "ls",
            GamepadStick::RightStick => "rs",
        };
        let want_left = if st.left { sx < -DIGITAL_STICK_OFF } else { sx < -DIGITAL_STICK_ON };
        let want_right = if st.right { sx > DIGITAL_STICK_OFF } else { sx > DIGITAL_STICK_ON };
        let want_up = if st.up { sy < -DIGITAL_STICK_OFF } else { sy < -DIGITAL_STICK_ON };
        let want_down = if st.down { sy > DIGITAL_STICK_OFF } else { sy > DIGITAL_STICK_ON };

        let pairs = [
            ("left", &mut st.left, want_left),
            ("right", &mut st.right, want_right),
            ("up", &mut st.up, want_up),
            ("down", &mut st.down, want_down),
        ];
        for (dir, flag, want) in pairs {
            if *flag != want {
                *flag = want;
                let token = format_gamepad_token(slot, &format!("{prefix}_{dir}"));
                let host_ev = if want {
                    HostInputEvent::KeyDown {
                        key: token,
                        qcode: None,
                    }
                } else {
                    HostInputEvent::KeyUp {
                        key: token,
                        qcode: None,
                    }
                };
                out.push(GamepadPollEvent::MappedKey { event: host_ev });
            }
        }
    }
}

fn emit_digital_diff(
    slot: u8,
    short: &'static str,
    flag: &mut bool,
    want: bool,
    cfg: &GamepadConfig,
    out: &mut Vec<GamepadPollEvent>,
) {
    if *flag == want {
        return;
    }
    *flag = want;
    if cfg.mode == GamepadMode::Native {
        out.push(GamepadPollEvent::Native(NativeGamepadEvent::Button {
            slot,
            token: short,
            down: want,
        }));
        return;
    }
    let token = format_gamepad_token(slot, short);
    let event = if want {
        HostInputEvent::KeyDown {
            key: token,
            qcode: None,
        }
    } else {
        HostInputEvent::KeyUp {
            key: token,
            qcode: None,
        }
    };
    out.push(GamepadPollEvent::MappedKey { event });
}
