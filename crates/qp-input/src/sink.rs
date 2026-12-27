//! Host/guest input event contracts, viewport coordinate mapping, and `InputSink`.

use std::borrow::Cow;

use qp_core::models::OrientationMode;
use serde::{Deserialize, Serialize};

use crate::InputError;

/// Multi-touch event phase matching `org.qemu.Display1.MultiTouch.SendEvent`.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TouchKind {
    Begin = 0,
    Update = 1,
    End = 2,
    Cancel = 3,
}

/// Zero-allocation guest event emitted to the paravirtual display/input transport.
#[derive(Debug, Clone, PartialEq)]
pub enum GuestInputEvent {
    /// Coordinates are in **guest pixels** (`0..guest_width`, `0..guest_height`).
    Touch {
        kind: TouchKind,
        slot: u64,
        x_px: f64,
        y_px: f64,
    },
    Key {
        qcode: u32,
        down: bool,
    },
    Text(String),
    NavBack,
    NavHome,
    NavRecent,
    Tilt {
        x: f32,
        y: f32,
        z: f32,
    },
}

/// Ultra-low-latency guest input destination (implemented by P2P D-Bus transport or test doubles).
pub trait InputSink: Send + 'static {
    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError>;

    /// Marks the start of a coalesced host input frame so transports supporting batched
    /// multi-touch (e.g. `MultiTouch.SendEvents`) can combine simultaneous slot updates.
    fn begin_batch(&mut self) {}

    /// Flushes any events buffered since [`Self::begin_batch`].
    fn end_batch(&mut self) -> Result<(), InputError> {
        Ok(())
    }

    fn flush(&mut self) -> Result<(), InputError> {
        Ok(())
    }
}

/// Host mouse buttons forwarded from GTK4/Wayland.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum HostMouseButton {
    Left,
    Right,
    Middle,
    Aux1,
    Aux2,
}

impl HostMouseButton {
    pub const fn binding_token(self) -> &'static str {
        match self {
            Self::Left => "mouse:left",
            Self::Right => "mouse:right",
            Self::Middle => "mouse:middle",
            Self::Aux1 => "mouse:x1",
            Self::Aux2 => "mouse:x2",
        }
    }
}

/// Host-side input and control events delivered to the dedicated input thread.
#[derive(Debug, Clone, PartialEq)]
pub enum HostInputEvent {
    KeyDown {
        key: String,
        qcode: Option<u32>,
    },
    KeyUp {
        key: String,
        qcode: Option<u32>,
    },
    /// Zero-allocation key press carrying a borrowed static canonical key token (or owned fallback).
    KeyDownCow {
        key: Cow<'static, str>,
        qcode: Option<u32>,
    },
    /// Zero-allocation key release carrying a borrowed static canonical key token (or owned fallback).
    KeyUpCow {
        key: Cow<'static, str>,
        qcode: Option<u32>,
    },
    /// Layout-aware zero-allocation key press carrying physical `qcode`, optional layout-resolved
    /// ASCII `layout_qcode`, and optional printable Unicode `text` for direct IME commit.
    KeyDownLocalized {
        key: Cow<'static, str>,
        qcode: Option<u32>,
        layout_qcode: Option<u32>,
        text: Option<char>,
    },
    /// Layout-aware zero-allocation key release matching [`Self::KeyDownLocalized`].
    KeyUpLocalized {
        key: Cow<'static, str>,
        qcode: Option<u32>,
        layout_qcode: Option<u32>,
    },
    MouseButton {
        button: HostMouseButton,
        down: bool,
        x: f64,
        y: f64,
    },
    MouseMoveAbs {
        x: f64,
        y: f64,
    },
    MouseMoveRel {
        dx: f64,
        dy: f64,
    },
    /// Relative pointer motion already paced by an upstream coalescer (e.g. direct `evdev`),
    /// avoiding a redundant second pacer stall in `KeymapperEngine`.
    MouseMoveRelPaced {
        dx: f64,
        dy: f64,
    },
    Scroll {
        dx: f64,
        dy: f64,
    },
    DirectTouch {
        kind: TouchKind,
        id: u64,
        x: f64,
        y: f64,
    },
    Text(String),
    NavBack,
    NavHome,
    NavRecent,
    FocusChanged(bool),
    ImeActive(bool),
    SetBypass(bool),
    SwitchScheme(String),
    LoadAppScheme {
        package: String,
    },
    UpdateViewport(ViewportGeometry),
    ToggleAimLock,
}

/// Display rotation of the guest surface relative to its native scanout dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestOrientation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl GuestOrientation {
    pub const fn is_quarter_turn(self) -> bool {
        matches!(self, Self::Deg90 | Self::Deg270)
    }

    pub fn from_mode(mode: OrientationMode) -> Self {
        match mode {
            OrientationMode::Portrait => Self::Deg90,
            OrientationMode::Landscape | OrientationMode::Custom => Self::Deg0,
        }
    }
}

/// Describes both guest framebuffer dimensions and the host drawable surface rectangle,
/// accounting for letterboxing, orientation rotation, and Android soft-bar / cutout safe insets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportGeometry {
    pub guest_width: u32,
    pub guest_height: u32,
    pub surface_x: f64,
    pub surface_y: f64,
    pub surface_width: f64,
    pub surface_height: f64,
    pub orientation: GuestOrientation,
    pub safe_inset_top_pct: f64,
    pub safe_inset_bottom_pct: f64,
    pub safe_inset_left_pct: f64,
    pub safe_inset_right_pct: f64,
    pub stretch_to_fill: bool,
}

impl Default for ViewportGeometry {
    fn default() -> Self {
        Self {
            guest_width: 1600,
            guest_height: 900,
            surface_x: 0.0,
            surface_y: 0.0,
            surface_width: 1600.0,
            surface_height: 900.0,
            orientation: GuestOrientation::Deg0,
            safe_inset_top_pct: 0.0,
            safe_inset_bottom_pct: 0.0,
            safe_inset_left_pct: 0.0,
            safe_inset_right_pct: 0.0,
            stretch_to_fill: false,
        }
    }
}

/// Drawable rectangle in host surface coordinates `(x, y, width, height)`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RectF {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ViewportGeometry {
    pub fn new(guest_width: u32, guest_height: u32) -> Self {
        Self {
            guest_width,
            guest_height,
            surface_width: guest_width as f64,
            surface_height: guest_height as f64,
            ..Self::default()
        }
    }

    /// Logical guest dimensions after orientation swap (used for aspect-ratio letterboxing).
    pub fn oriented_guest_size(&self) -> (f64, f64) {
        let w = self.guest_width.max(1) as f64;
        let h = self.guest_height.max(1) as f64;
        if self.orientation.is_quarter_turn() {
            (h, w)
        } else {
            (w, h)
        }
    }

    /// Computes the aspect-preserved guest image rectangle inside the host surface (letterbox/pillarbox removed).
    pub fn letterboxed_rect(&self) -> RectF {
        let sw = self.surface_width.max(0.0);
        let sh = self.surface_height.max(0.0);
        if sw <= 0.0 || sh <= 0.0 {
            return RectF {
                x: self.surface_x,
                y: self.surface_y,
                width: 0.0,
                height: 0.0,
            };
        }
        if self.stretch_to_fill {
            return RectF {
                x: self.surface_x,
                y: self.surface_y,
                width: sw,
                height: sh,
            };
        }
        let (gw, gh) = self.oriented_guest_size();
        let guest_aspect = gw / gh;
        let surf_aspect = sw / sh;
        if surf_aspect > guest_aspect {
            let w = sh * guest_aspect;
            RectF {
                x: self.surface_x + (sw - w) * 0.5,
                y: self.surface_y,
                width: w,
                height: sh,
            }
        } else {
            let h = sw / guest_aspect;
            RectF {
                x: self.surface_x,
                y: self.surface_y + (sh - h) * 0.5,
                width: sw,
                height: h,
            }
        }
    }

    /// Computes the usable drawable content rectangle excluding both letterboxing and safe insets.
    pub fn content_rect(&self) -> RectF {
        let lb = self.letterboxed_rect();
        let left = clamp_inset(self.safe_inset_left_pct) / 100.0;
        let right = clamp_inset(self.safe_inset_right_pct) / 100.0;
        let top = clamp_inset(self.safe_inset_top_pct) / 100.0;
        let bottom = clamp_inset(self.safe_inset_bottom_pct) / 100.0;

        let frac_w = (1.0 - left - right).max(0.01);
        let frac_h = (1.0 - top - bottom).max(0.01);
        RectF {
            x: lb.x + lb.width * left,
            y: lb.y + lb.height * top,
            width: lb.width * frac_w,
            height: lb.height * frac_h,
        }
    }

    /// Converts normalized percentage coordinates `(0..100, 0..100)` into guest **pixel** coordinates
    /// `[0, guest_width - 1] x [0, guest_height - 1]`, applying safe insets and orientation rotation.
    pub fn norm_to_guest_px(&self, x_pct: f64, y_pct: f64) -> (f64, f64) {
        if self.guest_width == 0 || self.guest_height == 0 {
            return (0.0, 0.0);
        }
        let nx = sanitize_pct(x_pct) / 100.0;
        let ny = sanitize_pct(y_pct) / 100.0;

        let left = clamp_inset(self.safe_inset_left_pct) / 100.0;
        let right = clamp_inset(self.safe_inset_right_pct) / 100.0;
        let top = clamp_inset(self.safe_inset_top_pct) / 100.0;
        let bottom = clamp_inset(self.safe_inset_bottom_pct) / 100.0;

        let u0 = left + nx * (1.0 - left - right).max(0.01);
        let v0 = top + ny * (1.0 - top - bottom).max(0.01);

        let (u, v) = rotate_to_native(u0, v0, self.orientation);
        let max_x = self.guest_width.saturating_sub(1) as f64;
        let max_y = self.guest_height.saturating_sub(1) as f64;
        let x_px = (u * self.guest_width as f64).clamp(0.0, max_x);
        let y_px = (v * self.guest_height as f64).clamp(0.0, max_y);
        (x_px, y_px)
    }

    /// Inverse mapping from native guest pixel coordinates to normalized content percentages `(0..100)`.
    pub fn guest_px_to_norm(&self, x_px: f64, y_px: f64) -> (f64, f64) {
        if self.guest_width == 0 || self.guest_height == 0 {
            return (0.0, 0.0);
        }
        let u = (x_px / self.guest_width as f64).clamp(0.0, 1.0);
        let v = (y_px / self.guest_height as f64).clamp(0.0, 1.0);
        let (u0, v0) = rotate_from_native(u, v, self.orientation);

        let left = clamp_inset(self.safe_inset_left_pct) / 100.0;
        let right = clamp_inset(self.safe_inset_right_pct) / 100.0;
        let top = clamp_inset(self.safe_inset_top_pct) / 100.0;
        let bottom = clamp_inset(self.safe_inset_bottom_pct) / 100.0;

        let span_x = (1.0 - left - right).max(0.01);
        let span_y = (1.0 - top - bottom).max(0.01);
        let nx = ((u0 - left) / span_x).clamp(0.0, 1.0) * 100.0;
        let ny = ((v0 - top) / span_y).clamp(0.0, 1.0) * 100.0;
        (nx, ny)
    }

    /// Converts normalized percentage coordinates `(0..100)` to host surface coordinates for overlay rendering.
    pub fn norm_to_surface_px(&self, x_pct: f64, y_pct: f64) -> (f64, f64) {
        let rect = self.content_rect();
        let nx = sanitize_pct(x_pct) / 100.0;
        let ny = sanitize_pct(y_pct) / 100.0;
        (rect.x + nx * rect.width, rect.y + ny * rect.height)
    }

    /// Converts host surface coordinates to normalized percentages `(0..100)`, returning `None`
    /// if the point lies inside a letterbox bar or outside the safe content rectangle.
    pub fn surface_to_norm(&self, sx: f64, sy: f64) -> Option<(f64, f64)> {
        let rect = self.content_rect();
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return None;
        }
        if sx < rect.x || sx > rect.x + rect.width || sy < rect.y || sy > rect.y + rect.height {
            return None;
        }
        let nx = ((sx - rect.x) / rect.width).clamp(0.0, 1.0) * 100.0;
        let ny = ((sy - rect.y) / rect.height).clamp(0.0, 1.0) * 100.0;
        Some((nx, ny))
    }

    /// Converts host surface coordinates to normalized percentages `(0..100)`, clamping drags to the content rect.
    pub fn surface_to_norm_clamped(&self, sx: f64, sy: f64) -> (f64, f64) {
        let rect = self.content_rect();
        if rect.width <= 0.0 || rect.height <= 0.0 {
            return (0.0, 0.0);
        }
        let nx = ((sx - rect.x) / rect.width).clamp(0.0, 1.0) * 100.0;
        let ny = ((sy - rect.y) / rect.height).clamp(0.0, 1.0) * 100.0;
        (nx, ny)
    }

    /// Maps a host surface coordinate directly into guest pixel space, stripping letterboxing.
    pub fn surface_to_guest_px(&self, sx: f64, sy: f64) -> (f64, f64) {
        let (nx, ny) = self.surface_to_norm_clamped(sx, sy);
        self.norm_to_guest_px(nx, ny)
    }
}

fn sanitize_pct(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

fn clamp_inset(pct: f64) -> f64 {
    if pct.is_finite() {
        pct.clamp(0.0, 45.0)
    } else {
        0.0
    }
}

fn rotate_to_native(u: f64, v: f64, orientation: GuestOrientation) -> (f64, f64) {
    match orientation {
        GuestOrientation::Deg0 => (u, v),
        GuestOrientation::Deg90 => (1.0 - v, u),
        GuestOrientation::Deg180 => (1.0 - u, 1.0 - v),
        GuestOrientation::Deg270 => (v, 1.0 - u),
    }
}

fn rotate_from_native(u: f64, v: f64, orientation: GuestOrientation) -> (f64, f64) {
    match orientation {
        GuestOrientation::Deg0 => (u, v),
        GuestOrientation::Deg90 => (v, 1.0 - u),
        GuestOrientation::Deg180 => (1.0 - u, 1.0 - v),
        GuestOrientation::Deg270 => (1.0 - v, u),
    }
}
