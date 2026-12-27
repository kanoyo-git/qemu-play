//! Zero-copy DMABUF guest viewport (`gdk4::DmabufTextureBuilder`), software fallback,
//! click-through Cairo keymapper HUD overlay, low-latency input capture, drag-drop scrim,
//! boot splash overlay, screen lock scrim, and shake animation.

use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use cairo::Context;
use gdk4::prelude::*;
use gdk4::{
    Cursor, DmabufTextureBuilder, FileList, MemoryFormat, MemoryTexture, Texture, TextureDownloader,
};
use gio::File as GioFile;
use gtk4::glib;
use gtk4::glib::translate::{IntoGlib, ToGlibPtr};
use gtk4::graphene::{Point, Rect};
use gtk4::gsk::ScalingFilter;
use gtk4::prelude::*;
use gtk4::subclass::prelude::*;
use gtk4::{
    Align, Box as GtkBox, DropTarget, EventControllerFocus, EventControllerKey,
    EventControllerLegacy, EventControllerMotion, EventControllerScroll,
    EventControllerScrollFlags, Label, Orientation, Overlay, ProgressBar, Snapshot, Widget,
};
use qp_core::i18n::{tr, Locale};
use qp_core::keymap::{ControlItem, ControlKind, ControlScheme, Point2D};
use qp_core::models::BootMilestone;
use qp_guest::installer::BundleFormat;
use qp_guest::media::MediaKind;
use qp_input::engine::OverlayActiveState;
use qp_input::qkey::{
    canonicalize_binding_token, evdev_to_qnum, gdk_ascii_keyval_to_qnum, gdk_event_to_canonical,
    gdk_keyval_to_qnum, is_host_meta_qnum,
};
use qp_input::sink::{GuestOrientation, HostInputEvent, HostMouseButton, ViewportGeometry};
use qp_input::worker::InputHandle;
use qp_qemu::{
    sanitize_fourcc, DmabufFrame, FrameEvent, FrameMailbox, FrameMetrics, MAX_DMABUF_PLANES,
};
use tracing::{debug, warn};

use crate::assets::icon_image;
use crate::pointer_lock::WaylandPointerLock;
use crate::state::{AppState, UiEvent};

const FPS_IDLE_DECAY: Duration = Duration::from_millis(1200);
const SHAKE_DURATION: Duration = Duration::from_millis(2000);
const SHAKE_AMPLITUDE_PX: f64 = 5.0;
const SNAP_SAMPLE_CAP: usize = 512;
const LETTERBOX_BG: gdk4::RGBA = gdk4::RGBA::new(0x0C as f32 / 255.0, 0x11 as f32 / 255.0, 0x20 as f32 / 255.0, 1.0);
const EDGE_SCROLL_STRIP_COLOR: gdk4::RGBA = gdk4::RGBA::new(0.23, 0.56, 0.92, 0.18);
const HUD_SPRITE_PAD: f64 = 6.0;
/// Strictly above `GDK_PRIORITY_REDRAW (120)` so incoming DMABUFs land before PAINT of the
/// same vblank, while staying below `GDK_PRIORITY_EVENTS (0)` so host input is never starved.
const FRAME_DRAIN_PRIORITY_RAW: i32 = 115;
const PUMP_IDLE_TICKS_BEFORE_SLEEP: u8 = 2;

/// Computes up to 4 non-overlapping margin strips around `(rx, ry, rw, rh)` inside `(sw, sh)`,
/// avoiding 100% overdraw behind the opaque guest video texture.
pub(crate) fn compute_letterbox_strips(
    sw: f32,
    sh: f32,
    rx: f32,
    ry: f32,
    rw: f32,
    rh: f32,
) -> ([Rect; 4], usize) {
    let mut strips = [Rect::zero(); 4];
    let mut count = 0usize;
    if sw <= 0.0 || sh <= 0.0 {
        return (strips, 0);
    }
    let vx0 = rx.clamp(0.0, sw);
    let vy0 = ry.clamp(0.0, sh);
    let vx1 = (rx + rw).clamp(0.0, sw);
    let vy1 = (ry + rh).clamp(0.0, sh);
    if vy0 > 0.0 {
        strips[count] = Rect::new(0.0, 0.0, sw, vy0);
        count += 1;
    }
    if vy1 < sh {
        strips[count] = Rect::new(0.0, vy1, sw, sh - vy1);
        count += 1;
    }
    let mid_h = vy1 - vy0;
    if mid_h > 0.0 {
        if vx0 > 0.0 {
            strips[count] = Rect::new(0.0, vy0, vx0, mid_h);
            count += 1;
        }
        if vx1 < sw {
            strips[count] = Rect::new(vx1, vy0, sw - vx1, mid_h);
            count += 1;
        }
    }
    (strips, count)
}

pub(crate) fn compute_timing_percentiles(samples_us: &[u32]) -> (f64, f64, f64, f64, f64) {
    if samples_us.is_empty() {
        return (0.0, 0.0, 0.0, 0.0, 0.0);
    }
    let mut sorted = samples_us.to_vec();
    sorted.sort_unstable();
    let n = sorted.len();
    let p50_ms = sorted[((n - 1) * 50) / 100] as f64 / 1000.0;
    let p95_ms = sorted[((n - 1) * 95) / 100] as f64 / 1000.0;
    let p99_ms = sorted[((n - 1) * 99) / 100] as f64 / 1000.0;
    let max_ms = sorted[n - 1] as f64 / 1000.0;
    let gt8_pct = sorted.iter().filter(|&&v| v > 8_330).count() as f64 / n as f64 * 100.0;
    (p50_ms, p95_ms, p99_ms, max_ms, gt8_pct)
}

mod imp {
    use super::*;

    pub struct GpuSurface {
        pub texture: RefCell<Option<Texture>>,
        pub y0_top: Cell<bool>,
        pub guest_width: Cell<u32>,
        pub guest_height: Cell<u32>,
        pub orientation: Cell<GuestOrientation>,
        pub stretch_to_fill: Cell<bool>,
        pub shake_offset_x: Cell<f64>,
        pub shake_offset_y: Cell<f64>,
        pub wake_cb: RefCell<Option<Rc<dyn Fn()>>>,
        pub frame_seq: Cell<u64>,
        pub last_snapped_seq: Cell<u64>,
        pub snap_count: Cell<u64>,
        pub snap_window_start: RefCell<Instant>,
        pub snap_fps: Cell<f64>,
        pub last_snap_at: Cell<Option<Instant>>,
        pub snap_dts_us: RefCell<Vec<u32>>,
        pub download_scratch: RefCell<Vec<u8>>,
    }

    impl Default for GpuSurface {
        fn default() -> Self {
            Self {
                texture: RefCell::new(None),
                y0_top: Cell::new(false),
                guest_width: Cell::new(0),
                guest_height: Cell::new(0),
                orientation: Cell::new(GuestOrientation::default()),
                stretch_to_fill: Cell::new(false),
                shake_offset_x: Cell::new(0.0),
                shake_offset_y: Cell::new(0.0),
                wake_cb: RefCell::new(None),
                frame_seq: Cell::new(0),
                last_snapped_seq: Cell::new(0),
                snap_count: Cell::new(0),
                snap_window_start: RefCell::new(Instant::now()),
                snap_fps: Cell::new(0.0),
                last_snap_at: Cell::new(None),
                snap_dts_us: RefCell::new(Vec::with_capacity(SNAP_SAMPLE_CAP)),
                download_scratch: RefCell::new(Vec::new()),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GpuSurface {
        const NAME: &'static str = "QemuPlayGpuSurface";
        type Type = super::GpuSurface;
        type ParentType = Widget;
    }

    impl ObjectImpl for GpuSurface {}

    impl WidgetImpl for GpuSurface {
        fn snapshot(&self, snapshot: &Snapshot) {
            let widget = self.obj();
            let sw = widget.width() as f64;
            let sh = widget.height() as f64;
            if sw <= 0.0 || sh <= 0.0 {
                return;
            }

            let tex_opt = self.texture.borrow().clone();
            let Some(tex) = tex_opt else {
                snapshot.append_color(&LETTERBOX_BG, &Rect::new(0.0, 0.0, sw as f32, sh as f32));
                return;
            };

            let seq = self.frame_seq.get();
            if seq != self.last_snapped_seq.get() {
                self.last_snapped_seq.set(seq);
                let now = Instant::now();
                if let Some(prev) = self.last_snap_at.replace(Some(now)) {
                    if tracing::enabled!(tracing::Level::DEBUG) {
                        let dt_us =
                            now.duration_since(prev).as_micros().min(u32::MAX as u128) as u32;
                        let mut dts = self.snap_dts_us.borrow_mut();
                        if dts.len() < SNAP_SAMPLE_CAP {
                            dts.push(dt_us);
                        }
                    }
                }
                let count = self.snap_count.get() + 1;
                self.snap_count.set(count);
                let elapsed = now.duration_since(*self.snap_window_start.borrow());
                if elapsed >= Duration::from_millis(500) {
                    self.snap_fps.set(count as f64 / elapsed.as_secs_f64());
                    self.snap_count.set(0);
                    *self.snap_window_start.borrow_mut() = now;
                }
            }

            let tex_w = tex.width().max(1) as u32;
            let tex_h = tex.height().max(1) as u32;
            let need_rotate_90 = self.orientation.get().is_quarter_turn() && tex_w > tex_h;
            let (gw, gh) = if need_rotate_90 {
                (tex_h, tex_w)
            } else {
                (tex_w, tex_h)
            };
            let vp = ViewportGeometry {
                guest_width: gw,
                guest_height: gh,
                surface_x: self.shake_offset_x.get(),
                surface_y: self.shake_offset_y.get(),
                surface_width: sw,
                surface_height: sh,
                orientation: GuestOrientation::Deg0,
                stretch_to_fill: self.stretch_to_fill.get(),
                ..ViewportGeometry::default()
            };
            let rect = vp.letterboxed_rect();
            // Snap 1-2 px fractional Wayland DPI rounding slivers to eliminate hairline bars.
            let (rx, ry, rw, rh) = if self.shake_offset_x.get() == 0.0
                && self.shake_offset_y.get() == 0.0
                && rect.x.abs() <= 2.0
                && rect.y.abs() <= 2.0
                && (sw - rect.width).abs() <= 4.0
                && (sh - rect.height).abs() <= 4.0
            {
                (0.0f32, 0.0f32, sw as f32, sh as f32)
            } else {
                (
                    rect.x as f32,
                    rect.y as f32,
                    rect.width as f32,
                    rect.height as f32,
                )
            };

            // Draw only the exposed letterbox/pillarbox margin strips outside the opaque video rect.
            let (strips, strip_count) =
                compute_letterbox_strips(sw as f32, sh as f32, rx, ry, rw, rh);
            for strip in &strips[..strip_count] {
                snapshot.append_color(&LETTERBOX_BG, strip);
            }

            // Use Linear instead of default Trilinear: GskGLRenderer generates a static
            // mipmapped copy on downscaled Trilinear nodes, freezing cached DMA-BUF textures
            // across live guest updates.
            if need_rotate_90 {
                snapshot.save();
                snapshot.translate(&Point::new(rx + rw * 0.5, ry + rh * 0.5));
                snapshot.rotate(90.0);
                if self.y0_top.get() {
                    snapshot.scale(1.0, -1.0);
                }
                snapshot.append_scaled_texture(
                    &tex,
                    ScalingFilter::Linear,
                    &Rect::new(-rh * 0.5, -rw * 0.5, rh, rw),
                );
                snapshot.restore();
            } else if self.y0_top.get() {
                snapshot.save();
                snapshot.translate(&Point::new(rx, ry + rh));
                snapshot.scale(1.0, -1.0);
                snapshot.append_scaled_texture(
                    &tex,
                    ScalingFilter::Linear,
                    &Rect::new(0.0, 0.0, rw, rh),
                );
                snapshot.restore();
            } else {
                snapshot.append_scaled_texture(
                    &tex,
                    ScalingFilter::Linear,
                    &Rect::new(rx, ry, rw, rh),
                );
            }
        }
    }
}

glib::wrapper! {
    pub struct GpuSurface(ObjectSubclass<imp::GpuSurface>)
        @extends Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl GpuSurface {
    pub fn new(guest_width: u32, guest_height: u32) -> Self {
        let obj: Self = glib::Object::new();
        obj.set_hexpand(true);
        obj.set_vexpand(true);
        obj.set_focusable(true);
        obj.set_can_focus(true);
        obj.imp().guest_width.set(guest_width.max(1));
        obj.imp().guest_height.set(guest_height.max(1));
        obj
    }

    pub fn set_frame(&self, tex: Texture, width: u32, height: u32, y0_top: bool) {
        let imp = self.imp();
        imp.guest_width.set(width.max(1));
        imp.guest_height.set(height.max(1));
        imp.y0_top.set(y0_top);
        imp.texture.replace(Some(tex));
        imp.frame_seq.set(imp.frame_seq.get().wrapping_add(1));
        self.queue_draw();
    }

    pub fn swap_texture(&self, tex: Texture) {
        let imp = self.imp();
        imp.texture.replace(Some(tex));
        imp.frame_seq.set(imp.frame_seq.get().wrapping_add(1));
        self.queue_draw();
    }

    pub fn clear_frame(&self) {
        let imp = self.imp();
        imp.texture.replace(None);
        imp.last_snap_at.set(None);
        imp.snap_fps.set(0.0);
        imp.snap_count.set(0);
        self.queue_draw();
    }

    pub fn presented_fps(&self) -> f64 {
        let imp = self.imp();
        let stale = imp
            .last_snap_at
            .get()
            .is_none_or(|t| t.elapsed() >= FPS_IDLE_DECAY);
        if stale {
            0.0
        } else {
            imp.snap_fps.get()
        }
    }

    pub fn take_snap_timing_stats(&self) -> (usize, f64, f64, f64, f64, f64) {
        let mut dts = self.imp().snap_dts_us.borrow_mut();
        let n = dts.len();
        let (p50, p95, p99, max, gt8) = compute_timing_percentiles(&dts);
        dts.clear();
        (n, p50, p95, p99, max, gt8)
    }

    pub fn reset_frame_stats(&self) {
        let imp = self.imp();
        imp.snap_count.set(0);
        imp.snap_fps.set(0.0);
        imp.last_snap_at.set(None);
        *imp.snap_window_start.borrow_mut() = Instant::now();
        imp.snap_dts_us.borrow_mut().clear();
    }

    pub fn set_guest_dimensions(&self, width: u32, height: u32, orientation: GuestOrientation) {
        let imp = self.imp();
        imp.guest_width.set(width.max(1));
        imp.guest_height.set(height.max(1));
        imp.orientation.set(orientation);
        self.queue_draw();
    }

    pub fn set_stretch_to_fill(&self, stretch: bool) {
        let imp = self.imp();
        if imp.stretch_to_fill.replace(stretch) != stretch {
            self.queue_draw();
        }
    }

    pub fn set_shake_offset(&self, dx: f64, dy: f64) {
        let imp = self.imp();
        imp.shake_offset_x.set(dx);
        imp.shake_offset_y.set(dy);
        self.queue_draw();
    }

    pub fn set_wake_callback(&self, cb: Option<Rc<dyn Fn()>>) {
        self.imp().wake_cb.replace(cb);
    }

    pub fn invoke_wake(&self) {
        let cb = self.imp().wake_cb.borrow().clone();
        if let Some(f) = cb {
            f();
        }
    }

    pub fn viewport_geometry(&self) -> ViewportGeometry {
        let imp = self.imp();
        ViewportGeometry {
            guest_width: imp.guest_width.get().max(1),
            guest_height: imp.guest_height.get().max(1),
            surface_x: 0.0,
            surface_y: 0.0,
            surface_width: self.width().max(1) as f64,
            surface_height: self.height().max(1) as f64,
            orientation: imp.orientation.get(),
            stretch_to_fill: imp.stretch_to_fill.get(),
            ..ViewportGeometry::default()
        }
    }

    /// Releases the persistent recording download scratch buffer when recording stops.
    pub fn release_download_scratch(&self) {
        let mut scratch = self.imp().download_scratch.borrow_mut();
        scratch.clear();
        scratch.shrink_to_fit();
    }

    /// Reads the latest frame back into straight RGBA8888 bytes for screenshots or recording
    /// using `gdk4::TextureDownloader` (direct GPU RGBA conversion, zero CPU BGRA->RGBA swap).
    pub fn download_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        let imp = self.imp();
        let tex = imp.texture.borrow().clone()?;
        let w = tex.width();
        let h = tex.height();
        if w <= 0 || h <= 0 {
            return None;
        }
        let stride = (w as usize).checked_mul(4)?;
        let total_bytes = stride.checked_mul(h as usize)?;
        let mut dl = TextureDownloader::new(&tex);
        dl.set_format(MemoryFormat::R8g8b8a8);
        let y0_top = imp.y0_top.get();
        let mut out: Vec<u8> = Vec::with_capacity(total_bytes);
        if y0_top {
            // Reuse a persistent scratch buffer across recorded frames and copy rows flipped
            // in one linear pass without zero-initializing or swapping B/R on the CPU.
            let mut scratch = imp.download_scratch.borrow_mut();
            if scratch.capacity() < total_bytes {
                scratch.clear();
                scratch.reserve(total_bytes);
            }
            // SAFETY: `scratch` has capacity >= `total_bytes` and `gdk_texture_downloader_download_into`
            // writes all `h * stride == total_bytes` bytes before we read them.
            unsafe {
                scratch.set_len(total_bytes);
                gdk4::ffi::gdk_texture_downloader_download_into(
                    dl.to_glib_none().0,
                    scratch.as_mut_ptr(),
                    stride,
                );
            }
            let h_usize = h as usize;
            for row in 0..h_usize {
                let src_row = h_usize - 1 - row;
                let start = src_row * stride;
                out.extend_from_slice(&scratch[start..start + stride]);
            }
        } else {
            // SAFETY: `out` has capacity >= `total_bytes` and `gdk_texture_downloader_download_into`
            // populates all `total_bytes` straight RGBA8888 bytes directly.
            unsafe {
                out.set_len(total_bytes);
                gdk4::ffi::gdk_texture_downloader_download_into(
                    dl.to_glib_none().0,
                    out.as_mut_ptr(),
                    stride,
                );
            }
        }
        Some((w as u32, h as u32, out))
    }
}

mod hud_imp {
    use super::*;

    #[derive(Clone, Copy)]
    pub(super) enum HudSpritePart {
        Full,
        AimMain,
        AimFire,
        AimFreeLook,
        MobaSkillMain,
        MobaSkillCancel,
        MobaDPadLine,
        EdgeScrollPill,
    }

    pub(super) struct CachedHudSprite {
        pub control_idx: usize,
        pub part: HudSpritePart,
        pub rect: Rect,
        pub px_w: i32,
        pub px_h: i32,
        pub origin_x: f64,
        pub origin_y: f64,
        pub inactive_tex: Option<Texture>,
        pub active_tex: Option<Texture>,
        pub aim_locked_tex: Option<Texture>,
    }

    #[derive(Default)]
    pub struct HudOverlay {
        pub(super) overlay_state: RefCell<Option<Rc<RefCell<OverlayRenderState>>>>,
        pub surface_ref: RefCell<Option<GpuSurface>>,
        sprites: RefCell<Vec<CachedHudSprite>>,
        static_color_rects: RefCell<Vec<(Rect, gdk4::RGBA)>>,
        pub cached_key: Cell<(i32, i32, i32, u32, u32, u8, bool)>,
        pub cached_scale: Cell<f64>,
        pub layout_dirty: Cell<bool>,
        pub surface_scale_signal: RefCell<Option<(gdk4::Surface, glib::SignalHandlerId)>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for HudOverlay {
        const NAME: &'static str = "QemuPlayHudOverlay";
        type Type = super::HudOverlay;
        type ParentType = Widget;
    }

    impl ObjectImpl for HudOverlay {}

    impl WidgetImpl for HudOverlay {
        fn realize(&self) {
            self.parent_realize();
            let widget = self.obj();
            if let Some(gdk_surf) = widget.native().and_then(|n| n.surface()) {
                let weak = widget.downgrade();
                let sig = gdk_surf.connect_scale_notify(move |_| {
                    if let Some(w) = weak.upgrade() {
                        w.imp().cached_scale.set(0.0);
                        w.mark_dirty();
                    }
                });
                self.surface_scale_signal.replace(Some((gdk_surf, sig)));
            }
        }

        fn unrealize(&self) {
            if let Some((gdk_surf, sig)) = self.surface_scale_signal.borrow_mut().take() {
                gdk_surf.disconnect(sig);
            }
            self.parent_unrealize();
        }

        fn snapshot(&self, snapshot: &Snapshot) {
            let widget = self.obj();
            let w = widget.width();
            let h = widget.height();
            if w <= 0 || h <= 0 {
                return;
            }

            let Some(ov_rc) = self.overlay_state.borrow().clone() else {
                return;
            };
            let Some(surf) = self.surface_ref.borrow().clone() else {
                return;
            };

            let ov = ov_rc.borrow();
            if ov.editor_open
                || !ov.visible
                || !ov.has_active_profile
                || ov.opacity <= 0.01
                || ov.scheme.controls.is_empty()
            {
                drop(ov);
                self.sprites.borrow_mut().clear();
                self.static_color_rects.borrow_mut().clear();
                self.layout_dirty.set(false);
                return;
            }

            let scale = if self.cached_scale.get() >= 1.0 {
                self.cached_scale.get()
            } else {
                let s = widget
                    .native()
                    .and_then(|n| n.surface())
                    .map(|s| s.scale())
                    .unwrap_or_else(|| widget.scale_factor() as f64)
                    .clamp(1.0, 4.0);
                self.cached_scale.set(s);
                s
            };
            let px_w = ((w as f64) * scale).ceil().max(1.0) as i32;
            let px_h = ((h as f64) * scale).ceil().max(1.0) as i32;
            let scale_milli = (scale * 1000.0).round() as i32;

            let mut vp = surf.viewport_geometry();
            vp.surface_width = w as f64;
            vp.surface_height = h as f64;
            let key = (
                px_w,
                px_h,
                scale_milli,
                vp.guest_width,
                vp.guest_height,
                vp.orientation as u8,
                vp.stretch_to_fill,
            );

            if self.layout_dirty.get() || self.cached_key.get() != key {
                let (new_sprites, new_rects) =
                    build_hud_sprites(w as f64, h as f64, scale, &vp, &ov.scheme);
                *self.sprites.borrow_mut() = new_sprites;
                *self.static_color_rects.borrow_mut() = new_rects;
                self.cached_key.set(key);
                self.layout_dirty.set(false);
            }

            let opacity = ov.opacity.clamp(0.0, 1.0) as f64;
            let aim_locked = ov.aim_locked;
            let pushed_opacity = opacity < 0.999;
            if pushed_opacity {
                snapshot.push_opacity(opacity);
            }

            for (rect, color) in self.static_color_rects.borrow().iter() {
                snapshot.append_color(color, rect);
            }

            let mut sprites = self.sprites.borrow_mut();
            for sprite in sprites.iter_mut() {
                let Some(item) = ov.scheme.controls.get(sprite.control_idx) else {
                    continue;
                };
                let active = ov.active_state.is_active(sprite.control_idx);
                let tex_ref: Option<&Texture> = match sprite.part {
                    HudSpritePart::MobaDPadLine => {
                        if !active {
                            None
                        } else {
                            if sprite.active_tex.is_none() {
                                sprite.active_tex = rasterize_hud_sprite_part(
                                    sprite,
                                    scale,
                                    &vp,
                                    item,
                                    true,
                                    aim_locked,
                                );
                            }
                            sprite.active_tex.as_ref()
                        }
                    }
                    HudSpritePart::MobaSkillCancel => sprite.inactive_tex.as_ref(),
                    HudSpritePart::AimMain => {
                        if aim_locked {
                            if sprite.aim_locked_tex.is_none() {
                                sprite.aim_locked_tex = rasterize_hud_sprite_part(
                                    sprite, scale, &vp, item, true, true,
                                );
                            }
                            sprite.aim_locked_tex.as_ref()
                        } else if active {
                            if sprite.active_tex.is_none() {
                                sprite.active_tex = rasterize_hud_sprite_part(
                                    sprite, scale, &vp, item, true, false,
                                );
                            }
                            sprite.active_tex.as_ref()
                        } else {
                            sprite.inactive_tex.as_ref()
                        }
                    }
                    _ => {
                        if active {
                            if sprite.active_tex.is_none() {
                                sprite.active_tex = rasterize_hud_sprite_part(
                                    sprite,
                                    scale,
                                    &vp,
                                    item,
                                    true,
                                    aim_locked,
                                );
                            }
                            sprite.active_tex.as_ref()
                        } else {
                            sprite.inactive_tex.as_ref()
                        }
                    }
                };
                if let Some(tex) = tex_ref {
                    snapshot.append_texture(tex, &sprite.rect);
                }
            }
            drop(sprites);
            drop(ov);

            if pushed_opacity {
                snapshot.pop();
            }
        }
    }
}

glib::wrapper! {
    pub struct HudOverlay(ObjectSubclass<hud_imp::HudOverlay>)
        @extends Widget,
        @implements gtk4::Accessible, gtk4::Buildable, gtk4::ConstraintTarget;
}

impl HudOverlay {
    fn new(overlay_state: Rc<RefCell<OverlayRenderState>>, surface: GpuSurface) -> Self {
        let obj: Self = glib::Object::new();
        obj.set_hexpand(true);
        obj.set_vexpand(true);
        obj.set_can_target(false);
        obj.set_focusable(false);
        let imp = obj.imp();
        imp.overlay_state.replace(Some(overlay_state));
        imp.surface_ref.replace(Some(surface));
        imp.layout_dirty.set(true);
        obj
    }

    /// Marks the control layout dirty (scheme change, resize, DPI scale, orientation).
    pub fn mark_dirty(&self) {
        self.imp().layout_dirty.set(true);
        self.queue_draw();
    }

    /// Repaints active-control highlights using cached per-control sprites without reallocating
    /// or re-rasterizing the full viewport.
    pub fn mark_active_dirty(&self) {
        self.queue_draw();
    }
}

const DMABUF_CACHE_CAPACITY: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
struct DmabufFormatKey {
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    num_planes: u32,
    y0_top: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DmabufCacheKey {
    st_dev: u64,
    st_ino: u64,
    extra_inos: [u64; MAX_DMABUF_PLANES - 1],
    width: u32,
    height: u32,
    fourcc: u32,
    modifier: u64,
    num_planes: u32,
    offsets: [u32; MAX_DMABUF_PLANES],
    strides: [u32; MAX_DMABUF_PLANES],
    y0_top: bool,
}

struct DmabufCacheEntry {
    key: DmabufCacheKey,
    /// Two textures backed by separate FDs to the same DMA-BUF inode so consecutive frames alternate
    /// `GdkTexture*` pointers and prevent `gsk_texture_node_diff()` from skipping viewport repaints.
    /// `tex_b` is built lazily on the second import to avoid doubling EGLImage creation on misses.
    tex_a: Texture,
    tex_b: Option<Texture>,
    tex_b_failed: bool,
    next_idx: u8,
    last_used: u64,
}

/// Reuses a single `DmabufTextureBuilder` and a 16-entry LRU cache (matching QEMU's 16-slot cache)
/// keyed by plane inodes, offsets, strides, and format metadata so patched `qemuplay-qemu` avoids
/// recreating `EGLImageKHR` at high FPS while forcing GSK GL to resample live GPU updates.
/// `gtk4::GraphicsOffload` regresses 240 Hz pacing to ~205 FPS under KWin/NVIDIA Wayland.
struct DmabufImporter {
    builder: DmabufTextureBuilder,
    last_format: DmabufFormatKey,
    cache: Vec<DmabufCacheEntry>,
    use_seq: u64,
    last_active_key: Option<DmabufCacheKey>,
    cache_hits: u64,
    cache_misses: u64,
}

impl Default for DmabufImporter {
    fn default() -> Self {
        Self {
            builder: DmabufTextureBuilder::new(),
            last_format: DmabufFormatKey::default(),
            cache: Vec::with_capacity(DMABUF_CACHE_CAPACITY),
            use_seq: 0,
            last_active_key: None,
            cache_hits: 0,
            cache_misses: 0,
        }
    }
}

impl DmabufImporter {
    fn reset_log(&mut self) {
        self.last_format = DmabufFormatKey::default();
        self.cache.clear();
        self.use_seq = 0;
        self.last_active_key = None;
        self.cache_hits = 0;
        self.cache_misses = 0;
    }

    fn take_cache_stats(&mut self) -> (u64, u64) {
        let stats = (self.cache_hits, self.cache_misses);
        self.cache_hits = 0;
        self.cache_misses = 0;
        stats
    }

    fn next_use_seq(&mut self) -> u64 {
        self.use_seq = self.use_seq.wrapping_add(1);
        self.use_seq
    }

    fn flip_active(&mut self) -> Option<(Texture, bool)> {
        let key = self.last_active_key?;
        let seq = self.next_use_seq();
        let entry = self.cache.iter_mut().find(|e| e.key == key)?;
        entry.last_used = seq;
        let tex = match entry.tex_b {
            Some(ref tex_b) => {
                let idx = entry.next_idx;
                entry.next_idx ^= 1;
                if idx == 0 {
                    entry.tex_a.clone()
                } else {
                    tex_b.clone()
                }
            }
            None => entry.tex_a.clone(),
        };
        Some((tex, entry.key.y0_top))
    }

    fn build_texture(
        &self,
        display: &gdk4::Display,
        fmt: &DmabufFormatKey,
        offsets: &[u32; MAX_DMABUF_PLANES],
        strides: &[u32; MAX_DMABUF_PLANES],
        fds: [Option<OwnedFd>; MAX_DMABUF_PLANES],
    ) -> Result<Texture, glib::Error> {
        let n_planes = fmt.num_planes as usize;
        self.builder.set_display(display);
        self.builder.set_width(fmt.width);
        self.builder.set_height(fmt.height);
        self.builder.set_fourcc(fmt.fourcc);
        self.builder.set_modifier(fmt.modifier);
        self.builder.set_n_planes(fmt.num_planes);
        self.builder.set_premultiplied(true);
        for plane in 0..n_planes {
            let fd = fds[plane].as_ref().expect("validated fd");
            self.builder.set_fd(plane as u32, fd.as_raw_fd());
            self.builder.set_offset(plane as u32, offsets[plane]);
            self.builder.set_stride(plane as u32, strides[plane]);
        }
        unsafe { self.builder.clone().build_with_release_func(move || drop(fds)) }
    }

    fn import(&mut self, display: &gdk4::Display, frame: DmabufFrame) -> Option<(Texture, bool)> {
        if frame.width == 0 || frame.height == 0 || frame.num_planes == 0 {
            return None;
        }
        let n_planes = frame.num_planes as usize;
        if n_planes > MAX_DMABUF_PLANES
            || (frame.fd_count as usize) < n_planes
            || frame.strides[0] == 0
        {
            debug!(
                w = frame.width,
                h = frame.height,
                planes = frame.num_planes,
                stride0 = frame.strides[0],
                "ignoring invalid or transient empty DMABUF frame"
            );
            return None;
        }
        for fd in frame.fds.iter().take(n_planes) {
            fd.as_ref()?;
        }

        let fourcc = sanitize_fourcc(frame.fourcc);
        let y0_top = frame.y0_top;
        let fmt = DmabufFormatKey {
            width: frame.width,
            height: frame.height,
            fourcc,
            modifier: frame.modifier,
            num_planes: frame.num_planes,
            y0_top,
        };
        if fmt != self.last_format {
            self.last_format = fmt;
            debug!(
                w = fmt.width,
                h = fmt.height,
                fourcc = format_args!("{:#010x}", fmt.fourcc),
                modifier = format_args!("{:#x}", fmt.modifier),
                y0_top = fmt.y0_top,
                planes = fmt.num_planes,
                "DMABUF scanout format active"
            );
        }

        let mut extra_inos = [0u64; MAX_DMABUF_PLANES - 1];
        let cache_key = frame.fds[0]
            .as_ref()
            .and_then(|fd0| nix::sys::stat::fstat(fd0).ok())
            .map(|st| {
                for (i, slot) in extra_inos.iter_mut().enumerate().take(n_planes.saturating_sub(1)) {
                    if let Some(fd_p) = frame.fds[i + 1].as_ref() {
                        *slot = nix::sys::stat::fstat(fd_p).map(|s| s.st_ino).unwrap_or(0);
                    }
                }
                DmabufCacheKey {
                    st_dev: st.st_dev,
                    st_ino: st.st_ino,
                    extra_inos,
                    width: frame.width,
                    height: frame.height,
                    fourcc,
                    modifier: frame.modifier,
                    num_planes: frame.num_planes,
                    offsets: frame.offsets,
                    strides: frame.strides,
                    y0_top,
                }
            });
        if let Some(key) = cache_key {
            if let Some(pos) = self.cache.iter().position(|e| e.key == key) {
                let seq = self.next_use_seq();
                if self.cache[pos].tex_b.is_none() && !self.cache[pos].tex_b_failed {
                    let built_b = self.build_texture(
                        display,
                        &fmt,
                        &frame.offsets,
                        &frame.strides,
                        frame.fds,
                    );
                    let entry = &mut self.cache[pos];
                    entry.last_used = seq;
                    self.last_active_key = Some(key);
                    self.cache_hits = self.cache_hits.saturating_add(1);
                    if let Ok(tex_b) = built_b {
                        entry.tex_b = Some(tex_b.clone());
                        entry.next_idx = 0;
                        return Some((tex_b, y0_top));
                    }
                    entry.tex_b_failed = true;
                    return Some((entry.tex_a.clone(), y0_top));
                }
                let entry = &mut self.cache[pos];
                entry.last_used = seq;
                let idx = entry.next_idx;
                entry.next_idx ^= 1;
                let tex = if idx == 0 {
                    entry.tex_a.clone()
                } else {
                    entry.tex_b.as_ref().unwrap_or(&entry.tex_a).clone()
                };
                self.last_active_key = Some(key);
                self.cache_hits = self.cache_hits.saturating_add(1);
                drop(frame);
                return Some((tex, y0_top));
            }
        }

        let built_a = self.build_texture(
            display,
            &fmt,
            &frame.offsets,
            &frame.strides,
            frame.fds,
        );
        match built_a {
            Ok(tex_a) => {
                self.cache_misses = self.cache_misses.saturating_add(1);
                if let Some(key) = cache_key {
                    let seq = self.next_use_seq();
                    if self.cache.len() >= DMABUF_CACHE_CAPACITY {
                        if let Some((evict_idx, _)) = self
                            .cache
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, e)| e.last_used)
                        {
                            self.cache.swap_remove(evict_idx);
                        }
                    }
                    self.cache.push(DmabufCacheEntry {
                        key,
                        tex_a: tex_a.clone(),
                        tex_b: None,
                        tex_b_failed: false,
                        next_idx: 0,
                        last_used: seq,
                    });
                    self.last_active_key = Some(key);
                }
                Some((tex_a, y0_top))
            }
            Err(err) => {
                warn!(?err, fourcc = format_args!("{fourcc:#010x}"), "DmabufTextureBuilder failed");
                None
            }
        }
    }
}

/// Imports a sanitized `DmabufFrame` zero-copy into a `gdk4::Texture`.
/// Keeps `frame.fds` alive until GTK/GSK invokes the release callback.
#[allow(dead_code)]
pub fn import_dmabuf_frame(display: &gdk4::Display, frame: DmabufFrame) -> Option<(Texture, bool)> {
    let mut importer = DmabufImporter::default();
    importer.import(display, frame)
}

struct OverlayRenderState {
    scheme: ControlScheme,
    visible: bool,
    editor_open: bool,
    has_active_profile: bool,
    opacity: f32,
    active_state: OverlayActiveState,
    aim_locked: bool,
}

type SwFrame = (u32, u32, Arc<[u8]>);

#[derive(Clone)]
pub struct GuestViewport {
    pub root: Overlay,
    pub surface: GpuSurface,
    hud_overlay: HudOverlay,
    overlay_state: Rc<RefCell<OverlayRenderState>>,
    boot_scrim: GtkBox,
    boot_progress: ProgressBar,
    boot_status: Label,
    boot_hint: Label,
    is_first_boot: Rc<Cell<bool>>,
    boot_milestone_rank: Rc<Cell<u8>>,
    fps_label: Label,
    fps_enabled: Rc<Cell<bool>>,
    last_fps_display: Rc<Cell<i32>>,
    expect_hw_gl: Rc<Cell<bool>>,
    expected_size: Rc<Cell<(u32, u32)>>,
    stable_target_frames: Rc<Cell<u8>>,
    last_target_frame_at: Rc<Cell<Option<Instant>>>,
    boot_shown_at: Rc<Cell<Option<Instant>>>,
    cached_input_handle: Rc<RefCell<Option<InputHandle>>>,
    cached_mailbox: Rc<RefCell<Option<FrameMailbox>>>,
    cached_metrics: Rc<RefCell<Option<Arc<FrameMetrics>>>>,
    cached_graphics_ready: Rc<Cell<bool>>,
    cached_recording: Rc<Cell<bool>>,
    cached_screen_locked: Rc<Cell<bool>>,
    cached_editor_open: Rc<Cell<bool>>,
    cached_pointer_locked: Rc<Cell<bool>>,
    cached_rec_fps: Rc<Cell<u32>>,
    eco_frame_interval: Rc<Cell<Option<Duration>>>,
    eco_timer_armed: Rc<Cell<bool>>,
    pump_tick_active: Rc<Cell<bool>>,
    pump_idle_ticks: Rc<Cell<u8>>,
    pump_state: Rc<RefCell<Option<AppState>>>,
    last_presented_at: Rc<Cell<Option<Instant>>>,
    dmabuf_importer: Rc<RefCell<DmabufImporter>>,
    last_overlay_version: Rc<Cell<u64>>,
    last_overlay_st_locked: Rc<Cell<bool>>,
    #[allow(dead_code)]
    lock_scrim: GtkBox,
    lock_label: Label,
    drop_label: Label,
    last_ptr_pos: Rc<Cell<Option<(f64, f64)>>>,
    last_sent_vp: Rc<Cell<Option<ViewportGeometry>>>,
    shake_start: Rc<Cell<Option<Instant>>>,
    shake_tick_active: Rc<Cell<bool>>,
    sw_latest: Rc<RefCell<Option<SwFrame>>>,
    frame_counter: Rc<Cell<u64>>,
    fps_window_start: Rc<Cell<Instant>>,
    current_fps: Rc<Cell<f64>>,
    last_fps_label_at: Rc<Cell<Instant>>,
    has_received_frame: Rc<Cell<bool>>,
    last_rec_push: Rc<Cell<Instant>>,
    diag_last_log: Rc<Cell<Instant>>,
    diag_drains: Rc<Cell<u64>>,
    diag_import_us_sum: Rc<Cell<u64>>,
    diag_import_count: Rc<Cell<u64>>,
    diag_prev_scanout: Rc<Cell<u64>>,
    diag_prev_update: Rc<Cell<u64>>,
    diag_prev_dropped: Rc<Cell<u64>>,
    pointer_lock: WaylandPointerLock,
    effective_aim_lock: Rc<Cell<bool>>,
}

impl GuestViewport {
    pub fn new(state: AppState) -> Self {
        let (gw, gh, orient, initial_scheme, ov_vis, has_prof, ov_op, locale, show_fps, hw_gl, rec_fps_init, is_first_boot) = {
            let st = state.lock();
            let inst = st.active_instance();
            let first = st.is_instance_first_boot(&st.active_instance_id);
            (
                inst.display.width,
                inst.display.height,
                GuestOrientation::from_mode(inst.display.orientation),
                st.active_scheme().clone(),
                st.overlay_visible,
                st.has_active_app_profile,
                st.overlay_opacity,
                st.locale(),
                inst.show_fps_overlay,
                inst.graphics.renderer_api.is_hardware(),
                inst.fps_cap.clamp(15, 60),
                first,
            )
        };

        let root = Overlay::new();
        root.set_hexpand(true);
        root.set_vexpand(true);
        root.add_css_class("qp-viewport");

        let surface = GpuSurface::new(gw, gh);
        surface.set_guest_dimensions(gw, gh, orient);
        root.set_child(Some(&surface));

        let overlay_state = Rc::new(RefCell::new(OverlayRenderState {
            scheme: initial_scheme,
            visible: ov_vis,
            editor_open: false,
            has_active_profile: has_prof,
            opacity: ov_op,
            active_state: OverlayActiveState::default(),
            aim_locked: false,
        }));

        // Click-through GPU-cached HUD overlay drawing all 15 control primitive badges.
        let hud_overlay = HudOverlay::new(Rc::clone(&overlay_state), surface.clone());
        {
            let ov = hud_overlay.clone();
            hud_overlay.connect_scale_factor_notify(move |w| {
                w.imp().cached_scale.set(0.0);
                ov.mark_dirty();
            });
        }
        root.add_overlay(&hud_overlay);
        hud_overlay.set_visible(
            ov_vis
                && has_prof
                && ov_op > 0.01
                && !overlay_state.borrow().scheme.controls.is_empty(),
        );

        // Bottom-left click-through FPS readout flush against the viewport edge.
        let fps_label = Label::new(Some("0 FPS"));
        fps_label.add_css_class("qp-fps-overlay");
        fps_label.add_css_class("qp-tabular");
        fps_label.set_width_chars(8);
        fps_label.set_xalign(0.0);
        fps_label.set_halign(Align::Start);
        fps_label.set_valign(Align::End);
        fps_label.set_margin_start(0);
        fps_label.set_margin_bottom(0);
        fps_label.set_can_target(false);
        fps_label.set_focusable(false);
        fps_label.set_visible(false);
        root.add_overlay(&fps_label);

        let cached_input_handle: Rc<RefCell<Option<InputHandle>>> = Rc::new(RefCell::new(None));
        let cached_screen_locked = Rc::new(Cell::new(false));
        let cached_editor_open = Rc::new(Cell::new(false));
        let cached_pointer_locked = Rc::new(Cell::new(false));
        let cached_rec_fps = Rc::new(Cell::new(rec_fps_init));

        // Branded boot splash matching QemuPlay guest bootanimation (#0C1120 midnight).
        // Dismissed once GraphicsReady fires so Android's live bootanimation plays seamlessly.
        let boot_scrim = GtkBox::new(Orientation::Vertical, 12);
        boot_scrim.add_css_class("qp-boot-scrim");
        boot_scrim.set_halign(Align::Fill);
        boot_scrim.set_valign(Align::Fill);
        boot_scrim.set_hexpand(true);
        boot_scrim.set_vexpand(true);
        boot_scrim.set_visible(false);

        let boot_center = GtkBox::new(Orientation::Vertical, 16);
        boot_center.set_halign(Align::Center);
        boot_center.set_valign(Align::Center);
        boot_center.set_hexpand(true);
        boot_center.set_vexpand(true);

        let boot_logo = icon_image("qemuplay-stacked-dark", 148);
        boot_logo.set_halign(Align::Center);

        let boot_progress = ProgressBar::new();
        boot_progress.set_size_request(280, -1);
        boot_progress.set_halign(Align::Center);
        boot_progress.set_fraction(0.08);

        let boot_status = Label::new(Some(tr(locale, "boot.starting")));
        boot_status.add_css_class("qp-section-heading");

        let boot_hint_key = if is_first_boot {
            "boot.first_boot_hint"
        } else {
            "boot.normal_boot_hint"
        };
        let boot_hint = Label::new(Some(tr(locale, boot_hint_key)));
        boot_hint.add_css_class("qp-muted");
        boot_hint.set_wrap(true);
        boot_hint.set_justify(gtk4::Justification::Center);
        boot_hint.set_max_width_chars(46);

        boot_center.append(&boot_logo);
        boot_center.append(&boot_progress);
        boot_center.append(&boot_status);
        boot_center.append(&boot_hint);
        boot_scrim.append(&boot_center);
        root.add_overlay(&boot_scrim);

        // Screen lock scrim blocking viewport input while keeping topbar reachable.
        let lock_scrim = GtkBox::new(Orientation::Vertical, 12);
        lock_scrim.add_css_class("qp-scrim");
        lock_scrim.set_visible(false);
        lock_scrim.set_can_target(true);
        let lock_center = GtkBox::new(Orientation::Vertical, 12);
        lock_center.set_halign(Align::Center);
        lock_center.set_valign(Align::Center);
        lock_center.set_hexpand(true);
        lock_center.set_vexpand(true);
        lock_center.append(&icon_image("lock-cursor", 48));
        let lock_label = Label::new(Some(tr(locale, "lock.screen_locked")));
        lock_label.add_css_class("qp-section-heading");
        lock_center.append(&lock_label);
        lock_scrim.append(&lock_center);
        root.add_overlay(&lock_scrim);

        // Translucent drag-over scrim for APK/XAPK and media file drops.
        let drop_scrim = GtkBox::new(Orientation::Vertical, 12);
        drop_scrim.add_css_class("qp-drop-overlay");
        drop_scrim.set_visible(false);
        drop_scrim.set_can_target(false);
        drop_scrim.set_margin_start(16);
        drop_scrim.set_margin_end(16);
        drop_scrim.set_margin_top(16);
        drop_scrim.set_margin_bottom(16);
        let drop_center = GtkBox::new(Orientation::Vertical, 10);
        drop_center.set_halign(Align::Center);
        drop_center.set_valign(Align::Center);
        drop_center.set_hexpand(true);
        drop_center.set_vexpand(true);
        drop_center.append(&icon_image("upload", 40));
        let drop_label = Label::new(Some(tr(locale, "home.drop_package")));
        drop_center.append(&drop_label);
        drop_scrim.append(&drop_center);
        root.add_overlay(&drop_scrim);

        let last_ptr_pos = Rc::new(Cell::new(None));
        let last_sent_vp = Rc::new(Cell::new(None));
        let pointer_lock = WaylandPointerLock::new();
        let effective_aim_lock = Rc::new(Cell::new(false));

        wire_input_controllers(
            &surface,
            &root,
            &drop_scrim,
            &drop_label,
            Arc::clone(&state),
            Rc::clone(&last_ptr_pos),
            pointer_lock.clone(),
            Rc::clone(&cached_input_handle),
            Rc::clone(&cached_screen_locked),
            Rc::clone(&cached_editor_open),
            Rc::clone(&cached_pointer_locked),
        );

        Self {
            root,
            surface,
            hud_overlay,
            overlay_state,
            boot_scrim,
            boot_progress,
            boot_status,
            boot_hint,
            is_first_boot: Rc::new(Cell::new(is_first_boot)),
            boot_milestone_rank: Rc::new(Cell::new(0)),
            fps_label,
            fps_enabled: Rc::new(Cell::new(show_fps)),
            last_fps_display: Rc::new(Cell::new(-1)),
            expect_hw_gl: Rc::new(Cell::new(hw_gl)),
            expected_size: Rc::new(Cell::new((gw.max(1), gh.max(1)))),
            stable_target_frames: Rc::new(Cell::new(0)),
            last_target_frame_at: Rc::new(Cell::new(None)),
            boot_shown_at: Rc::new(Cell::new(None)),
            cached_input_handle,
            cached_mailbox: Rc::new(RefCell::new(None)),
            cached_metrics: Rc::new(RefCell::new(None)),
            cached_graphics_ready: Rc::new(Cell::new(false)),
            cached_recording: Rc::new(Cell::new(false)),
            cached_screen_locked,
            cached_editor_open,
            cached_pointer_locked,
            cached_rec_fps,
            eco_frame_interval: Rc::new(Cell::new(None)),
            eco_timer_armed: Rc::new(Cell::new(false)),
            pump_tick_active: Rc::new(Cell::new(false)),
            pump_idle_ticks: Rc::new(Cell::new(0)),
            pump_state: Rc::new(RefCell::new(None)),
            last_presented_at: Rc::new(Cell::new(None)),
            dmabuf_importer: Rc::new(RefCell::new(DmabufImporter::default())),
            last_overlay_version: Rc::new(Cell::new(0)),
            last_overlay_st_locked: Rc::new(Cell::new(false)),
            lock_scrim,
            lock_label,
            drop_label,
            last_ptr_pos,
            last_sent_vp,
            shake_start: Rc::new(Cell::new(None)),
            shake_tick_active: Rc::new(Cell::new(false)),
            sw_latest: Rc::new(RefCell::new(None)),
            frame_counter: Rc::new(Cell::new(0)),
            fps_window_start: Rc::new(Cell::new(Instant::now())),
            current_fps: Rc::new(Cell::new(0.0)),
            last_fps_label_at: Rc::new(Cell::new(Instant::now())),
            has_received_frame: Rc::new(Cell::new(false)),
            last_rec_push: Rc::new(Cell::new(Instant::now())),
            diag_last_log: Rc::new(Cell::new(Instant::now())),
            diag_drains: Rc::new(Cell::new(0)),
            diag_import_us_sum: Rc::new(Cell::new(0)),
            diag_import_count: Rc::new(Cell::new(0)),
            diag_prev_scanout: Rc::new(Cell::new(0)),
            diag_prev_update: Rc::new(Cell::new(0)),
            diag_prev_dropped: Rc::new(Cell::new(0)),
            pointer_lock,
            effective_aim_lock,
        }
    }

    pub fn start_frame_pump(&self, state: AppState) {
        self.pump_state.replace(Some(state));
        let vp = self.clone();
        self.surface.set_wake_callback(Some(Rc::new(move || {
            vp.drain_event_driven();
        })));
        let vp_map = self.clone();
        self.surface.connect_map(move |_| {
            vp_map.drain_event_driven();
        });
        self.drain_event_driven();
    }

    fn ensure_pump_tick_callback(&self) {
        if self.pump_tick_active.replace(true) {
            return;
        }
        self.pump_idle_ticks.set(0);
        let vp = self.clone();
        self.surface.add_tick_callback(move |_, _| {
            let Some(state) = vp.pump_state.borrow().clone() else {
                vp.pump_tick_active.set(false);
                return glib::ControlFlow::Break;
            };
            let Some(mb) = vp.cached_mailbox.borrow().clone() else {
                vp.pump_tick_active.set(false);
                return glib::ControlFlow::Break;
            };
            if vp.eco_frame_interval.get().is_some() {
                vp.pump_tick_active.set(false);
                vp.drain_event_driven();
                return glib::ControlFlow::Break;
            }
            if mb.has_pending() {
                vp.pump_idle_ticks.set(0);
                vp.drain_once(&state, &mb);
                return glib::ControlFlow::Continue;
            }
            let idle = vp.pump_idle_ticks.get().saturating_add(1);
            if idle >= PUMP_IDLE_TICKS_BEFORE_SLEEP {
                if mb.arm_waker() {
                    vp.pump_tick_active.set(false);
                    vp.pump_idle_ticks.set(0);
                    return glib::ControlFlow::Break;
                }
                vp.pump_idle_ticks.set(0);
                vp.drain_once(&state, &mb);
            } else {
                vp.pump_idle_ticks.set(idle);
            }
            glib::ControlFlow::Continue
        });
    }

    fn drain_event_driven(&self) {
        let Some(state) = self.pump_state.borrow().clone() else {
            return;
        };
        let Some(mb) = self.cached_mailbox.borrow().clone() else {
            return;
        };
        if self.has_received_frame.get() {
            if let Some(interval) = self.eco_frame_interval.get() {
                if let Some(prev) = self.last_presented_at.get() {
                    let elapsed = Instant::now().saturating_duration_since(prev);
                    if elapsed < interval {
                        let remaining = interval - elapsed;
                        if !self.eco_timer_armed.replace(true) {
                            let vp = self.clone();
                            glib::timeout_add_local_once(remaining, move || {
                                vp.eco_timer_armed.set(false);
                                vp.drain_event_driven();
                            });
                        }
                        return;
                    }
                }
            }
        }
        self.drain_once(&state, &mb);
        if self.surface.is_mapped() && self.eco_frame_interval.get().is_none() {
            // While mapped and active, drain inside GdkFrameClock::UPDATE strictly before PAINT
            // of the same vblank (zero missed frames and zero paint starvation at 240-1000 Hz).
            self.ensure_pump_tick_callback();
            return;
        }
        if mb.arm_waker() {
            return;
        }
        if self.eco_frame_interval.get().is_some() {
            self.drain_event_driven();
            return;
        }
        let vp = self.clone();
        glib::idle_add_local_full(glib::Priority::from(125), move || {
            vp.drain_event_driven();
            glib::ControlFlow::Break
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sync_cached_runtime_state(
        &self,
        handle: Option<InputHandle>,
        mailbox: Option<FrameMailbox>,
        metrics: Option<Arc<FrameMetrics>>,
        graphics_ready: bool,
        recording: bool,
        screen_locked: bool,
        editor_open: bool,
        pointer_locked: bool,
        hw_gl: bool,
        rec_fps: u32,
    ) {
        let mailbox_changed = match (self.cached_mailbox.borrow().as_ref(), mailbox.as_ref()) {
            (None, None) => false,
            (Some(old), Some(new)) => !old.same_instance(new),
            _ => true,
        };
        let handle_changed = {
            let prev_inst = self
                .cached_input_handle
                .borrow()
                .as_ref()
                .map(|h| h.instance_id().clone());
            let next_inst = handle.as_ref().map(|h| h.instance_id().clone());
            prev_inst != next_inst
        };
        if mailbox_changed || handle_changed || handle.is_none() {
            self.last_overlay_version.set(0);
        }
        // Switching the VM under a focused widget does not fire GTK's focus-enter signal.
        if handle_changed && self.surface.has_focus() {
            if let Some(next) = &handle {
                let _ = next.send(HostInputEvent::FocusChanged(true));
            }
        }
        self.cached_input_handle.replace(handle);
        self.cached_screen_locked.set(screen_locked);
        let editor_changed = self.cached_editor_open.replace(editor_open) != editor_open;
        self.overlay_state.borrow_mut().editor_open = editor_open;
        self.sync_hud_visibility();
        if editor_changed {
            self.hud_overlay.mark_dirty();
        }
        self.cached_pointer_locked.set(pointer_locked);
        self.expect_hw_gl.set(hw_gl);
        self.cached_rec_fps.set(rec_fps.clamp(15, 60));
        self.cached_graphics_ready.set(graphics_ready);
        if self.cached_recording.replace(recording) && !recording {
            self.surface.release_download_scratch();
        }
        self.cached_metrics.replace(metrics);

        if mailbox_changed {
            if let Some(old) = self.cached_mailbox.borrow().as_ref() {
                old.set_waker(None);
            }
            // An idle VM may only send damage notifications until its next scanout.
            // Keep its texture with that VM, never on the newly selected surface.
            let parked = self.pump_state.borrow().as_ref().and_then(|state| {
                let mut st = state.lock();
                let surface = self.surface.imp();
                if let Some(old) = self.cached_mailbox.borrow().as_ref() {
                    if let Some(run) = st
                        .running
                        .values_mut()
                        .find(|r| r.frame_mailbox.same_instance(old))
                    {
                        run.parked_frame = surface.texture.take().map(|t| (t, surface.y0_top.get()));
                    }
                }
                let next = mailbox.as_ref()?;
                let id = st.active_instance_id.clone();
                let run = st.running.get_mut(&id)?;
                debug_assert!(run.frame_mailbox.same_instance(next));
                run.parked_frame.take()
            });
            self.reset_frame_state();
            if let Some((tex, y0_top)) = parked {
                let (w, h) = (tex.width() as u32, tex.height() as u32);
                self.surface.set_frame(tex, w, h, y0_top);
                self.has_received_frame.set(true);
            }
            self.diag_prev_scanout.set(0);
            self.diag_prev_update.set(0);
            self.diag_prev_dropped.set(0);
            if let Some(ref mb) = mailbox {
                let main_ctx = glib::MainContext::default();
                let surf_weak = glib::SendWeakRef::from(self.surface.downgrade());
                let waker_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
                mb.set_waker(Some(Arc::new(move || {
                    if !waker_flag.swap(true, std::sync::atomic::Ordering::AcqRel) {
                        let flag = Arc::clone(&waker_flag);
                        let surf = surf_weak.clone();
                        main_ctx.invoke_with_priority(
                            glib::Priority::from(FRAME_DRAIN_PRIORITY_RAW),
                            move || {
                            flag.store(false, std::sync::atomic::Ordering::Release);
                            if let Some(widget) = surf.upgrade() {
                                widget.invoke_wake();
                            }
                        });
                    }
                })));
            }
            self.cached_mailbox.replace(mailbox);
            if self.cached_mailbox.borrow().is_some() {
                self.drain_event_driven();
            }
        }
    }

    pub fn set_eco_frame_interval(&self, interval: Option<Duration>) {
        self.eco_frame_interval.set(interval);
    }

    pub fn set_fps_overlay(&self, enabled: bool, fps: f64) {
        self.fps_enabled.set(enabled);
        let visible = enabled && !self.boot_scrim.is_visible() && self.has_received_frame.get();
        if self.fps_label.is_visible() != visible {
            self.fps_label.set_visible(visible);
        }
        if visible {
            let rounded = fps.round().max(0.0) as i32;
            let now = Instant::now();
            if self.last_fps_display.get() != rounded
                && now.duration_since(self.last_fps_label_at.get()) >= Duration::from_millis(500)
            {
                self.last_fps_display.set(rounded);
                self.last_fps_label_at.set(now);
                self.fps_label.set_text(&format!("{rounded} FPS"));
            }
        }
    }

    /// Drains the latest frame from the mailbox on demand (event-driven, zero empty-tick polling).
    fn drain_once(&self, state: &AppState, mb: &FrameMailbox) {
        if self.effective_aim_lock.get() && !self.pointer_lock.is_evdev_active() {
            self.pointer_lock.dispatch_pending();
        }

        let drained = mb.take();
        let dropped_total = mb.dropped_count();
        let mut latest_dmabuf: Option<DmabufFrame> = None;
        let mut latest_sw: Option<(u32, u32, u32, Arc<[u8]>)> = None;
        let mut saw_dmabuf_update = drained.dmabuf_update;
        let mut saw_disabled = drained.disabled;
        match drained.latest_frame {
            Some(FrameEvent::Dmabuf(frame)) => {
                latest_dmabuf = Some(frame);
            }
            Some(FrameEvent::SwScanout {
                width,
                height,
                stride,
                rgba,
            }) => {
                latest_sw = Some((width, height, stride, rgba));
            }
            Some(FrameEvent::DmabufUpdate) => {
                saw_dmabuf_update = true;
            }
            Some(FrameEvent::Disabled) => {
                saw_disabled = true;
            }
            None => {}
        }

        let metrics = self.cached_metrics.borrow().clone();
        let dbus_fps = metrics.as_ref().map(|m| m.fps_1s_fast()).unwrap_or(0.0);
        let rec_fps = self.cached_rec_fps.get();
        let hw_gl = self.expect_hw_gl.get();
        let (exp_w, exp_h) = self.expected_size.get();
        let fallback_expired = self
            .boot_shown_at
            .get()
            .is_some_and(|t| t.elapsed() >= Duration::from_secs(12));

        let now = Instant::now();
        let mut presented = false;
        let mut frame_ready_to_reveal = false;
        if let Some(frame) = latest_dmabuf {
            let w = frame.width;
            let h = frame.height;
            let matches_target = (w.abs_diff(exp_w) <= 8 && h == exp_h)
                || (w == exp_h && h.abs_diff(exp_w) <= 8);
            // Suppress transient 4:3 pre-boot scanouts while the splash scrim covers startup.
            if hw_gl && !self.has_received_frame.get() && !matches_target && !fallback_expired {
                if self.boot_shown_at.get().is_none() {
                    self.boot_shown_at.set(Some(now));
                }
                debug!(w, h, exp_w, exp_h, "suppressing pre-boot non-target DMABUF scanout");
            } else {
                let display = self.surface.display();
                let import_start = Instant::now();
                let imported = self.dmabuf_importer.borrow_mut().import(&display, frame);
                let import_us = import_start.elapsed().as_micros() as u64;
                self.diag_import_us_sum
                    .set(self.diag_import_us_sum.get().saturating_add(import_us));
                self.diag_import_count
                    .set(self.diag_import_count.get().saturating_add(1));
                if let Some((tex, y0_top)) = imported {
                    self.surface.set_frame(tex, w, h, y0_top);
                    self.sw_latest.replace(None);
                    self.has_received_frame.set(true);
                    presented = true;
                    if matches_target || fallback_expired {
                        let consecutive = self
                            .last_target_frame_at
                            .get()
                            .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(500));
                        let streak = if consecutive {
                            self.stable_target_frames.get().saturating_add(1)
                        } else {
                            1
                        };
                        self.stable_target_frames.set(streak);
                        self.last_target_frame_at.set(Some(now));
                        if streak >= 3 || fallback_expired {
                            frame_ready_to_reveal = true;
                        }
                    }
                }
            }
        } else if let Some((w, h, stride, rgba)) = latest_sw {
            // In hardware GL mode ignore early 2D VGA/fbcon scanouts so the splash never flashes 4:3.
            if hw_gl && !self.has_received_frame.get() && !fallback_expired {
                if self.boot_shown_at.get().is_none() {
                    self.boot_shown_at.set(Some(now));
                }
                debug!(w, h, "suppressing pre-boot software scanout in hardware GL mode");
            } else if w > 0 && h > 0 && stride >= w.saturating_mul(4) && !rgba.is_empty() {
                self.sw_latest.replace(Some((w, h, Arc::clone(&rgba))));
                let bytes = glib::Bytes::from_owned(rgba);
                let tex = MemoryTexture::new(
                    w as i32,
                    h as i32,
                    MemoryFormat::R8g8b8a8,
                    &bytes,
                    stride as usize,
                );
                self.surface.set_frame(tex.upcast::<Texture>(), w, h, false);
                self.has_received_frame.set(true);
                presented = true;
                frame_ready_to_reveal = true;
            }
        } else if saw_dmabuf_update && self.has_received_frame.get() {
            // FrameMailbox already drops 1:1 paired UpdateDMABUF right after ScanoutDMABUF;
            // swap the ping-pong texture handle on standalone updates so GSK repaints live pixels.
            if let Some((tex, _)) = self.dmabuf_importer.borrow_mut().flip_active() {
                self.surface.swap_texture(tex);
            } else {
                self.surface.queue_draw();
            }
            presented = true;
        } else if saw_disabled && !self.has_received_frame.get() {
            self.dmabuf_importer.borrow_mut().reset_log();
            self.surface.clear_frame();
        }

        if frame_ready_to_reveal && !self.cached_graphics_ready.get() {
            let notify_ready_id = {
                let mut st = state.lock();
                let active_id = st.active_instance_id.clone();
                if let Some(run) = st.running.get_mut(&active_id) {
                    if run.frame_mailbox.same_instance(mb) && !run.graphics_ready_notified {
                        run.graphics_ready_notified = true;
                        run.runner.notify_graphics_ready();
                        Some(active_id)
                    } else {
                        None
                    }
                } else {
                    None
                }
            };
            self.cached_graphics_ready.set(true);
            if let Some(id) = notify_ready_id {
                state.lock().emit(UiEvent::BootMilestone {
                    id,
                    milestone: BootMilestone::GraphicsReady,
                });
            }
        }

        if presented {
            self.diag_drains.set(self.diag_drains.get().saturating_add(1));
            self.last_presented_at.set(Some(now));
        } else {
            let stale = self
                .last_presented_at
                .get()
                .is_none_or(|t| now.duration_since(t) >= FPS_IDLE_DECAY);
            if stale && (self.current_fps.get() != 0.0 || self.frame_counter.get() != 0) {
                self.current_fps.set(0.0);
                self.frame_counter.set(0);
            }
        }

        let diag_elapsed = now.duration_since(self.diag_last_log.get());
        if diag_elapsed >= Duration::from_secs(1) {
            if tracing::enabled!(tracing::Level::DEBUG) {
                let (dmabuf_hits, dmabuf_misses) =
                    self.dmabuf_importer.borrow_mut().take_cache_stats();
                let (snap_n, snap_p50_ms, snap_p95_ms, snap_p99_ms, snap_max_ms, snap_gt8_pct) =
                    self.surface.take_snap_timing_stats();
                let secs = diag_elapsed.as_secs_f64();
                let drain_fps = self.diag_drains.get() as f64 / secs;
                let snap_fps = self.surface.presented_fps();
                let fc_fps = self.surface.frame_clock().map(|fc| fc.fps()).unwrap_or(0.0);
                let import_cnt = self.diag_import_count.get();
                let avg_import_us = self
                    .diag_import_us_sum
                    .get()
                    .checked_div(import_cnt)
                    .unwrap_or(0);
                let event_counts = metrics.as_ref().map(|m| m.event_counts()).unwrap_or((0, 0));
                let scanout_delta = event_counts.0.saturating_sub(self.diag_prev_scanout.get());
                let update_delta = event_counts.1.saturating_sub(self.diag_prev_update.get());
                let dropped_delta = dropped_total.saturating_sub(self.diag_prev_dropped.get());
                debug!(
                    dbus_fps = format_args!("{dbus_fps:.1}"),
                    drain_fps = format_args!("{drain_fps:.1}"),
                    snap_fps = format_args!("{snap_fps:.1}"),
                    fc_fps = format_args!("{fc_fps:.1}"),
                    snap_n,
                    snap_p50_ms = format_args!("{snap_p50_ms:.2}"),
                    snap_p95_ms = format_args!("{snap_p95_ms:.2}"),
                    snap_p99_ms = format_args!("{snap_p99_ms:.2}"),
                    snap_max_ms = format_args!("{snap_max_ms:.2}"),
                    snap_gt8_pct = format_args!("{snap_gt8_pct:.1}"),
                    avg_import_us,
                    dmabuf_hits,
                    dmabuf_misses,
                    scanout_delta,
                    update_delta,
                    dropped_delta,
                    "frame pipeline telemetry"
                );
                self.diag_prev_scanout.set(event_counts.0);
                self.diag_prev_update.set(event_counts.1);
                self.diag_prev_dropped.set(dropped_total);
            }
            self.diag_drains.set(0);
            self.diag_import_us_sum.set(0);
            self.diag_import_count.set(0);
            self.diag_last_log.set(now);
        }

        if presented {
            let count = self.frame_counter.get() + 1;
            self.frame_counter.set(count);
            let elapsed = now.duration_since(self.fps_window_start.get());
            if elapsed >= Duration::from_millis(500) {
                self.current_fps.set(count as f64 / elapsed.as_secs_f64());
                self.frame_counter.set(0);
                self.fps_window_start.set(now);
            }

            if self.cached_recording.get() {
                let frame_interval = Duration::from_secs_f64(1.0 / rec_fps as f64);
                if now.duration_since(self.last_rec_push.get()) >= frame_interval {
                    let rec_tx = {
                        let st = state.lock();
                        st.running
                            .get(&st.active_instance_id)
                            .filter(|run| run.frame_mailbox.same_instance(mb))
                            .and_then(|run| run.recording.as_ref().map(|r| r.frame_tx.clone()))
                    };
                    if let Some(tx) = rec_tx {
                        if !tx.is_full() {
                            if let Some(rgba) = self.capture_rgba() {
                                let _ = tx.try_send(rgba);
                                self.last_rec_push.set(now);
                            }
                        }
                    } else {
                        self.cached_recording.set(false);
                        self.surface.release_download_scratch();
                    }
                }
            }
        }

        // Keep InputRuntime's ViewportGeometry synced with GTK4 layout changes.
        if let Some(ref handle) = *self.cached_input_handle.borrow() {
            let vp = self.surface.viewport_geometry();
            if self.last_sent_vp.get() != Some(vp)
                && handle.send(HostInputEvent::UpdateViewport(vp)).is_ok()
            {
                self.last_sent_vp.set(Some(vp));
            }
            let has_profile = self.overlay_state.borrow().has_active_profile;
            let locked_now = if has_profile {
                self.cached_pointer_locked.get() || handle.is_pointer_locked()
            } else {
                false
            };
            if locked_now != self.effective_aim_lock.get() {
                self.overlay_state.borrow_mut().aim_locked = locked_now;
                self.apply_pointer_lock(locked_now);
                self.sync_hud_visibility();
                if self.overlay_state.borrow().visible {
                    self.hud_overlay.mark_active_dirty();
                }
            }
        }
    }

    pub fn current_fps(&self) -> f64 {
        let eco_active = self.eco_frame_interval.get().is_some();
        let guest_fps = self
            .cached_metrics
            .borrow()
            .as_ref()
            .map(|m| m.fps_1s_live());
        let snap = self.surface.presented_fps();
        let drain = if self
            .last_presented_at
            .get()
            .is_some_and(|t| t.elapsed() < FPS_IDLE_DECAY)
        {
            self.current_fps.get()
        } else {
            0.0
        };
        select_hud_fps(eco_active, guest_fps, snap, drain)
    }

    #[allow(dead_code)]
    pub fn has_frame(&self) -> bool {
        self.has_received_frame.get()
    }

    fn reset_frame_state(&self) {
        self.dmabuf_importer.borrow_mut().reset_log();
        self.surface.clear_frame();
        self.sw_latest.replace(None);
        self.last_sent_vp.set(None);
        self.overlay_state.borrow_mut().active_state = OverlayActiveState::default();
        self.has_received_frame.set(false);
        self.fps_window_start.set(Instant::now());
        self.current_fps.set(0.0);
        self.frame_counter.set(0);
        self.last_fps_display.set(-1);
        self.stable_target_frames.set(0);
        self.last_target_frame_at.set(None);
        self.last_presented_at.set(None);
        self.diag_drains.set(0);
        self.boot_milestone_rank.set(0);
        self.surface.reset_frame_stats();
        self.fps_label.set_visible(false);
    }

    pub fn capture_rgba(&self) -> Option<(u32, u32, Vec<u8>)> {
        if let Some((w, h, ref buf)) = *self.sw_latest.borrow() {
            return Some((w, h, buf.to_vec()));
        }
        self.surface.download_rgba()
    }

    fn sync_hud_visibility(&self) {
        let visible = {
            let ov = self.overlay_state.borrow();
            !ov.editor_open
                && !self.boot_scrim.is_visible()
                && ov.visible
                && ov.opacity > 0.01
                && ov.has_active_profile
                && !ov.scheme.controls.is_empty()
        };
        if self.hud_overlay.is_visible() != visible {
            self.hud_overlay.set_visible(visible);
        }
    }

    pub fn set_scheme(&self, scheme: ControlScheme) {
        let has_profile = !scheme.controls.is_empty();
        let mut ov = self.overlay_state.borrow_mut();
        ov.scheme = scheme;
        ov.has_active_profile = has_profile;
        if !has_profile {
            ov.aim_locked = false;
            ov.active_state = OverlayActiveState::default();
        }
        drop(ov);
        if !has_profile && self.effective_aim_lock.get() {
            self.apply_pointer_lock(false);
        }
        self.sync_hud_visibility();
        self.hud_overlay.mark_dirty();
    }

    pub fn set_editor_open(&self, open: bool) {
        self.cached_editor_open.set(open);
        self.overlay_state.borrow_mut().editor_open = open;
        self.sync_hud_visibility();
        self.hud_overlay.mark_dirty();
    }

    pub fn set_overlay_visible(&self, visible: bool) {
        self.overlay_state.borrow_mut().visible = visible;
        self.sync_hud_visibility();
        self.hud_overlay.mark_dirty();
    }

    pub fn set_overlay_opacity(&self, opacity: f32) {
        self.overlay_state.borrow_mut().opacity = opacity.clamp(0.0, 1.0);
        self.sync_hud_visibility();
        self.hud_overlay.queue_draw();
    }

    pub fn set_aim_locked(&self, locked: bool) {
        self.overlay_state.borrow_mut().aim_locked = locked;
        self.apply_pointer_lock(locked);
        self.hud_overlay.mark_active_dirty();
    }

    pub fn is_aim_locked(&self) -> bool {
        self.effective_aim_lock.get()
    }

    fn apply_pointer_lock(&self, locked: bool) {
        let prev = self.effective_aim_lock.replace(locked);
        if locked {
            let hidden = Cursor::from_name("none", None);
            self.surface.set_cursor(hidden.as_ref());
            if !self.pointer_lock.has_lock_request() {
                let handle_opt = self.cached_input_handle.borrow().clone();
                let native_surface = self.surface.native().and_then(|n| n.surface());
                let seat = self.surface.display().default_seat();
                let allow_evdev = self
                    .surface
                    .root()
                    .and_then(|r| r.downcast::<gtk4::Window>().ok())
                    .is_none_or(|w| w.is_active());
                let vcpu_count = self
                    .pump_state
                    .borrow()
                    .as_ref()
                    .map(|s| s.lock().active_instance().vcpu_count.max(1) as usize);
                let on_evdev_start: Option<Box<dyn FnOnce() + Send>> = vcpu_count.map(|vcpus| {
                    Box::new(move || {
                        qp_qemu::apply_host_thread_tuning_role(
                            vcpus,
                            qp_qemu::HostThreadRole::Support,
                            true,
                        );
                    }) as Box<dyn FnOnce() + Send>
                });
                let engaged = match (native_surface, seat, handle_opt) {
                    (Some(gdk_surface), Some(gdk_seat), Some(handle)) => {
                        self.pointer_lock.lock_with_tuning(
                            &gdk_surface,
                            &gdk_seat,
                            handle,
                            allow_evdev,
                            on_evdev_start,
                        )
                    }
                    _ => false,
                };
                if !engaged && !prev {
                    debug!("aim lock using cursor-delta fallback");
                }
            }
        } else {
            self.pointer_lock.unlock();
            self.surface.set_cursor(None);
            self.last_ptr_pos.set(None);
        }
    }

    pub fn refresh_overlay_active(&self, _state: &AppState) {
        let st_locked = self.cached_pointer_locked.get();
        if self.effective_aim_lock.get() {
            self.pointer_lock.dispatch_pending();
        }
        let handle_guard = self.cached_input_handle.borrow();
        let mut desired_lock = st_locked;
        if let Some(ref handle) = *handle_guard {
            // Keep ViewportGeometry synced even when the guest is idle (0 FPS) in event-driven mode.
            let vp = self.surface.viewport_geometry();
            if self.last_sent_vp.get() != Some(vp)
                && handle.send(HostInputEvent::UpdateViewport(vp)).is_ok()
            {
                self.last_sent_vp.set(Some(vp));
            }
            let ov_ver = handle.overlay_version();
            if ov_ver == self.last_overlay_version.get()
                && st_locked == self.last_overlay_st_locked.get()
            {
                let has_profile = self.overlay_state.borrow().has_active_profile;
                let fast_lock = if has_profile {
                    st_locked | handle.is_pointer_locked()
                } else {
                    false
                };
                if fast_lock != self.effective_aim_lock.get() {
                    self.apply_pointer_lock(fast_lock);
                }
                return;
            }
            let active_snap = handle.overlay_active_state();
            self.last_overlay_version.set(ov_ver);
            self.last_overlay_st_locked.set(st_locked);
            desired_lock = if active_snap.has_active_profile {
                desired_lock | active_snap.aim_locked
            } else {
                false
            };
            let mut ov = self.overlay_state.borrow_mut();
            let active_changed = ov.active_state.active_mask_lo != active_snap.active_mask_lo
                || ov.active_state.active_mask_hi != active_snap.active_mask_hi
                || ov.active_state.active_extra != active_snap.active_extra;
            let mode_changed = ov.aim_locked != desired_lock
                || ov.has_active_profile != active_snap.has_active_profile;
            if active_changed || mode_changed {
                if active_changed {
                    ov.active_state = active_snap.clone();
                } else {
                    ov.active_state.has_active_profile = active_snap.has_active_profile;
                    ov.active_state.aim_locked = active_snap.aim_locked;
                    ov.active_state.aim_suspended = active_snap.aim_suspended;
                }
                ov.aim_locked = desired_lock;
                ov.has_active_profile = active_snap.has_active_profile;
                // Redraws reuse cached per-control Cairo textures without full-viewport rasterization.
                let should_redraw = ov.visible
                    && ov.opacity > 0.01
                    && (mode_changed || !desired_lock);
                drop(ov);
                if mode_changed {
                    self.sync_hud_visibility();
                }
                if should_redraw {
                    self.hud_overlay.mark_active_dirty();
                }
            }
        } else if self.last_overlay_st_locked.replace(st_locked) == st_locked {
            return;
        }
        drop(handle_guard);
        if desired_lock != self.effective_aim_lock.get() {
            self.apply_pointer_lock(desired_lock);
        }
    }

    pub fn set_orientation(&self, width: u32, height: u32, orientation: GuestOrientation) {
        self.expected_size.set((width.max(1), height.max(1)));
        self.surface.set_guest_dimensions(width, height, orientation);
        self.last_sent_vp.set(None);
        self.hud_overlay.mark_dirty();
    }

    pub fn set_stretch_to_fill(&self, stretch: bool) {
        self.surface.set_stretch_to_fill(stretch);
        self.last_sent_vp.set(None);
        self.hud_overlay.mark_dirty();
    }

    pub fn set_first_boot(&self, first_boot: bool, locale: Locale) {
        self.is_first_boot.set(first_boot);
        let key = if first_boot {
            "boot.first_boot_hint"
        } else {
            "boot.normal_boot_hint"
        };
        self.boot_hint.set_text(tr(locale, key));
    }

    pub fn set_boot_visible(&self, visible: bool) {
        self.boot_scrim.set_visible(visible);
        self.sync_hud_visibility();
        self.fps_label
            .set_visible(!visible && self.fps_enabled.get() && self.has_received_frame.get());
        if visible {
            self.boot_milestone_rank.set(0);
            self.boot_progress.set_fraction(0.08);
            self.stable_target_frames.set(0);
            self.last_target_frame_at.set(None);
            self.boot_shown_at.set(Some(Instant::now()));
        } else {
            self.boot_shown_at.set(None);
            self.hud_overlay.mark_dirty();
        }
    }

    pub fn set_provision_progress(&self, label: &str, fraction: f32) {
        self.set_boot_visible(true);
        self.boot_status.set_text(label);
        if fraction > 0.0 {
            self.boot_progress.set_fraction(fraction.into());
        } else {
            self.boot_progress.pulse();
        }
    }

    pub fn set_boot_milestone(&self, milestone: BootMilestone, locale: Locale) {
        let (rank, frac, key) = match milestone {
            BootMilestone::ProcessStarted => (1, 0.20, "boot.starting"),
            BootMilestone::DisksValidated => (2, 0.40, "boot.stage_disks"),
            BootMilestone::KernelBooting => (3, 0.65, "boot.stage_kernel"),
            BootMilestone::GraphicsReady => (4, 1.0, "boot.stage_graphics"),
            BootMilestone::GuestDaemonReady => (5, 1.0, "boot.stage_services"),
            BootMilestone::BootCompleted => (6, 1.0, "boot.stage_services"),
        };
        if rank < self.boot_milestone_rank.get() {
            return;
        }
        self.boot_milestone_rank.set(rank);
        self.boot_progress.set_fraction(frac);
        self.boot_status.set_text(tr(locale, key));
        if matches!(milestone, BootMilestone::GraphicsReady | BootMilestone::BootCompleted) {
            self.set_boot_visible(false);
        }
    }

    #[allow(dead_code)]
    pub fn set_screen_locked(&self, locked: bool) {
        self.lock_scrim.set_visible(locked);
    }

    pub fn trigger_shake(&self) {
        let animations_on = gtk4::Settings::default()
            .map(|s| s.is_gtk_enable_animations())
            .unwrap_or(true);
        if !animations_on {
            return;
        }
        self.shake_start.set(Some(Instant::now()));
        if self.shake_tick_active.replace(true) {
            return;
        }

        let start_cell = Rc::clone(&self.shake_start);
        let active_cell = Rc::clone(&self.shake_tick_active);
        let surf = self.surface.clone();
        self.surface.add_tick_callback(move |_, _| {
            let Some(start) = start_cell.get() else {
                surf.set_shake_offset(0.0, 0.0);
                active_cell.set(false);
                return glib::ControlFlow::Break;
            };
            let elapsed = start.elapsed();
            if elapsed >= SHAKE_DURATION {
                surf.set_shake_offset(0.0, 0.0);
                start_cell.set(None);
                active_cell.set(false);
                return glib::ControlFlow::Break;
            }
            let p = elapsed.as_secs_f64() / SHAKE_DURATION.as_secs_f64();
            let decay = (1.0 - p).max(0.0);
            let dx = (p * std::f64::consts::PI * 24.0).sin() * SHAKE_AMPLITUDE_PX * decay;
            let dy = (p * std::f64::consts::PI * 18.0).cos() * SHAKE_AMPLITUDE_PX * 0.6 * decay;
            surf.set_shake_offset(dx, dy);
            glib::ControlFlow::Continue
        });
    }

    pub fn update_locale(&self, locale: Locale) {
        self.boot_status.set_text(tr(locale, "boot.starting"));
        let hint_key = if self.is_first_boot.get() {
            "boot.first_boot_hint"
        } else {
            "boot.normal_boot_hint"
        };
        self.boot_hint.set_text(tr(locale, hint_key));
        self.lock_label.set_text(tr(locale, "lock.screen_locked"));
        self.drop_label.set_text(tr(locale, "home.drop_package"));
    }

    #[allow(dead_code)]
    pub fn queue_hud_redraw(&self) {
        self.hud_overlay.mark_dirty();
    }
}

fn is_blocked_host_keyval(raw: u32) -> bool {
    matches!(
        raw,
        // Windows / Super / Meta keys must never minimize or leave Android apps.
        0xffeb | 0xffec | 0xffe7 | 0xffe8
        // XKB layout group switch keys (e.g. Alt+Shift -> ISO_Next_Group).
        | 0xfe08..=0xfe0f
    )
}

#[allow(clippy::too_many_arguments)]
fn wire_input_controllers(
    surface: &GpuSurface,
    root: &Overlay,
    drop_scrim: &GtkBox,
    drop_label: &Label,
    state: AppState,
    last_ptr_pos: Rc<Cell<Option<(f64, f64)>>>,
    pointer_lock: WaylandPointerLock,
    cached_input_handle: Rc<RefCell<Option<InputHandle>>>,
    cached_screen_locked: Rc<Cell<bool>>,
    cached_editor_open: Rc<Cell<bool>>,
    cached_pointer_locked: Rc<Cell<bool>>,
) {
    // Keyboard events -> lock-free InputHandle channel. Physical keycodes drive game bindings
    // regardless of host layout, while printable Unicode characters from GTK4/XKB route to the
    // guest IME when an Android text field is focused.
    let key_ctrl = EventControllerKey::new();
    {
        let h_press = Rc::clone(&cached_input_handle);
        let sl_press = Rc::clone(&cached_screen_locked);
        let ed_press = Rc::clone(&cached_editor_open);
        let pl_press = pointer_lock.clone();
        key_ctrl.connect_key_pressed(move |_, keyval, keycode, mods| {
            if sl_press.get() || ed_press.get() {
                return glib::Propagation::Proceed;
            }
            let Some(ref handle) = *h_press.borrow() else {
                return glib::Propagation::Proceed;
            };
            if pl_press.has_lock_request() && !pl_press.is_evdev_active() {
                pl_press.dispatch_pending();
            }
            let raw = keyval.into_glib();
            let phys_qnum = evdev_to_qnum(keycode.saturating_sub(8));
            if phys_qnum.is_some_and(is_host_meta_qnum) || is_blocked_host_keyval(raw) {
                return glib::Propagation::Proceed;
            }
            let has_cmd_mod = mods.intersects(
                gdk4::ModifierType::CONTROL_MASK
                    | gdk4::ModifierType::ALT_MASK
                    | gdk4::ModifierType::SUPER_MASK
                    | gdk4::ModifierType::META_MASK,
            );
            let text = if has_cmd_mod {
                None
            } else {
                keyval.to_unicode().filter(|ch| !ch.is_control())
            };
            let canonical = gdk_event_to_canonical(keycode, raw);
            if canonical.is_none() && text.is_none() {
                return glib::Propagation::Proceed;
            }
            let qcode = phys_qnum.or_else(|| gdk_keyval_to_qnum(raw));
            let layout_qcode = gdk_ascii_keyval_to_qnum(raw);
            let _ = handle.send(HostInputEvent::KeyDownLocalized {
                key: Cow::Borrowed(canonical.unwrap_or("")),
                qcode,
                layout_qcode,
                text,
            });
            glib::Propagation::Stop
        });
    }
    {
        let h_rel = Rc::clone(&cached_input_handle);
        let sl_rel = Rc::clone(&cached_screen_locked);
        let ed_rel = Rc::clone(&cached_editor_open);
        let pl_rel = pointer_lock.clone();
        key_ctrl.connect_key_released(move |_, keyval, keycode, _mods| {
            if sl_rel.get() || ed_rel.get() {
                return;
            }
            let Some(ref handle) = *h_rel.borrow() else {
                return;
            };
            if pl_rel.has_lock_request() && !pl_rel.is_evdev_active() {
                pl_rel.dispatch_pending();
            }
            let raw = keyval.into_glib();
            let phys_qnum = evdev_to_qnum(keycode.saturating_sub(8));
            if phys_qnum.is_some_and(is_host_meta_qnum) || is_blocked_host_keyval(raw) {
                return;
            }
            let Some(canonical) = gdk_event_to_canonical(keycode, raw) else {
                return;
            };
            let qcode = phys_qnum.or_else(|| gdk_keyval_to_qnum(raw));
            let layout_qcode = gdk_ascii_keyval_to_qnum(raw);
            let _ = handle.send(HostInputEvent::KeyUpLocalized {
                key: Cow::Borrowed(canonical),
                qcode,
                layout_qcode,
            });
        });
    }
    surface.add_controller(key_ctrl);

    // Raw mouse buttons via EventControllerLegacy so concurrent presses (e.g. LMB+RMB while
    // holding movement keys) are never cancelled by GTK4's single-sequence GestureClick recognizer.
    let btn_ctrl = EventControllerLegacy::new();
    {
        let h_btn = Rc::clone(&cached_input_handle);
        let sl_btn = Rc::clone(&cached_screen_locked);
        let ed_btn = Rc::clone(&cached_editor_open);
        let pl_flag_btn = Rc::clone(&cached_pointer_locked);
        let pl_btn = pointer_lock.clone();
        let surf_ref = surface.clone();
        btn_ctrl.connect_event(move |_, event| {
            let ev_type = event.event_type();
            let down = match ev_type {
                gdk4::EventType::ButtonPress => true,
                gdk4::EventType::ButtonRelease => false,
                _ => return glib::Propagation::Proceed,
            };
            let Some(btn_ev) = event.downcast_ref::<gdk4::ButtonEvent>() else {
                return glib::Propagation::Proceed;
            };
            if down && !surf_ref.has_focus() {
                surf_ref.grab_focus();
            }
            if sl_btn.get() || ed_btn.get() {
                return glib::Propagation::Proceed;
            }
            let Some(ref handle) = *h_btn.borrow() else {
                return glib::Propagation::Proceed;
            };
            let Some(button) = map_mouse_button(btn_ev.button()) else {
                return glib::Propagation::Proceed;
            };
            // Do not start a guest touch when clicking the active window resize border:
            // toplevel.begin_resize steals the Wayland pointer grab without sending ButtonRelease,
            // which would leave a stuck touch contact on Android's bottom gesture bar.
            if down && button == HostMouseButton::Left && !pl_flag_btn.get() {
                if let (Some((ev_x, ev_y)), Some(root_w)) = (event.position(), surf_ref.root()) {
                    if let Ok(win) = root_w.downcast::<gtk4::Window>() {
                        if !win.is_maximized() && !win.is_fullscreen() {
                            let ww = win.width() as f64;
                            let wh = win.height() as f64;
                            if ev_x <= 5.0 || ev_x >= ww - 5.0 || ev_y <= 5.0 || ev_y >= wh - 5.0 {
                                return glib::Propagation::Proceed;
                            }
                        }
                    }
                }
            }
            // Flush any queued Wayland relative motion before button transitions to preserve causal order.
            if pl_btn.has_lock_request() && !pl_btn.is_evdev_active() {
                pl_btn.dispatch_pending();
            }
            let (x, y) = if pl_flag_btn.get() {
                (0.0, 0.0)
            } else if let Some((ev_x, ev_y)) = event.position() {
                if let Some(native) = surf_ref.native() {
                    let (nx, ny) = native.surface_transform();
                    native
                        .compute_point(
                            &surf_ref,
                            &Point::new((ev_x - nx) as f32, (ev_y - ny) as f32),
                        )
                        .map(|pt| (pt.x() as f64, pt.y() as f64))
                        .unwrap_or((ev_x, ev_y))
                } else {
                    (ev_x, ev_y)
                }
            } else {
                (0.0, 0.0)
            };
            let _ = handle.send(HostInputEvent::MouseButton {
                button,
                down,
                x,
                y,
            });
            glib::Propagation::Stop
        });
    }
    surface.add_controller(btn_ctrl);

    // Pointer motion -> absolute when unlocked, relative deltas when FPS aim-locked.
    let motion = EventControllerMotion::new();
    {
        let h_mv = Rc::clone(&cached_input_handle);
        let sl_mv = Rc::clone(&cached_screen_locked);
        let ed_mv = Rc::clone(&cached_editor_open);
        let pl_flag = Rc::clone(&cached_pointer_locked);
        let last_pos = Rc::clone(&last_ptr_pos);
        let pl_mv = pointer_lock.clone();
        motion.connect_motion(move |_, x, y| {
            if sl_mv.get() || ed_mv.get() {
                last_pos.set(Some((x, y)));
                return;
            }
            let Some(ref handle) = *h_mv.borrow() else {
                last_pos.set(Some((x, y)));
                return;
            };
            if pl_flag.get() || handle.is_pointer_locked() {
                if pl_mv.is_wayland_lock_active() {
                    return;
                }
                pl_mv.dispatch_pending();
                if !pl_mv.is_receiving_relative_motion() {
                    if let Some((lx, ly)) = last_pos.get() {
                        let dx = x - lx;
                        let dy = y - ly;
                        if dx.abs() > 0.01 || dy.abs() > 0.01 {
                            let _ = handle.send(HostInputEvent::MouseMoveRel { dx, dy });
                        }
                    }
                }
            } else {
                let _ = handle.send(HostInputEvent::MouseMoveAbs { x, y });
            }
            last_pos.set(Some((x, y)));
        });
    }
    {
        let last_pos = Rc::clone(&last_ptr_pos);
        motion.connect_leave(move |_| {
            last_pos.set(None);
        });
    }
    surface.add_controller(motion);

    // Scroll wheel -> InputHandle.
    let scroll = EventControllerScroll::new(EventControllerScrollFlags::BOTH_AXES);
    {
        let h_sc = Rc::clone(&cached_input_handle);
        let sl_sc = Rc::clone(&cached_screen_locked);
        let ed_sc = Rc::clone(&cached_editor_open);
        scroll.connect_scroll(move |_, dx, dy| {
            if sl_sc.get() || ed_sc.get() {
                return glib::Propagation::Proceed;
            }
            if let Some(ref handle) = *h_sc.borrow() {
                let _ = handle.send(HostInputEvent::Scroll { dx, dy });
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    surface.add_controller(scroll);

    // Window/surface focus tracking releases stuck contacts and cursor lock cleanly.
    let focus = EventControllerFocus::new();
    {
        let st_in = Arc::clone(&state);
        focus.connect_enter(move |_| {
            if let Some(handle) = st_in.lock().active_input_handle() {
                let _ = handle.send(HostInputEvent::FocusChanged(true));
            }
        });
    }
    {
        let st_out = Arc::clone(&state);
        let pl_out = pointer_lock.clone();
        focus.connect_leave(move |_| {
            pl_out.unlock();
            let mut st = st_out.lock();
            if let Some(handle) = st.active_input_handle() {
                let _ = handle.send(HostInputEvent::FocusChanged(false));
            }
            if st.pointer_locked {
                st.pointer_locked = false;
                st.emit(UiEvent::PointerLockChanged(false));
            }
        });
    }
    surface.add_controller(focus);

    {
        let pl_unmap = pointer_lock;
        surface.connect_unmap(move |_| {
            pl_unmap.unlock();
        });
    }

    // File drag-and-drop overlay supporting `.apk`/`.xapk`/`.apkm`/`.apks` and media imports.
    let drop_target = DropTarget::new(glib::Type::INVALID, gdk4::DragAction::COPY);
    drop_target.set_types(&[FileList::static_type(), GioFile::static_type()]);
    {
        let scrim = drop_scrim.clone();
        let label = drop_label.clone();
        let st_enter = Arc::clone(&state);
        drop_target.connect_enter(move |_, _, _| {
            let locale = st_enter.lock().locale();
            label.set_text(tr(locale, "home.drop_package"));
            scrim.set_visible(true);
            gdk4::DragAction::COPY
        });
    }
    {
        let scrim = drop_scrim.clone();
        drop_target.connect_leave(move |_| {
            scrim.set_visible(false);
        });
    }
    {
        let scrim = drop_scrim.clone();
        let st_drop = Arc::clone(&state);
        drop_target.connect_drop(move |_, value, _, _| {
            scrim.set_visible(false);
            let files: Vec<GioFile> = if let Ok(list) = value.get::<FileList>() {
                list.files()
            } else if let Ok(file) = value.get::<GioFile>() {
                vec![file]
            } else {
                Vec::new()
            };
            handle_dropped_files(&st_drop, files)
        });
    }
    root.add_controller(drop_target);
}

pub fn handle_dropped_files(state: &AppState, files: Vec<GioFile>) -> bool {
    if files.is_empty() {
        return false;
    }
    let st = state.lock();
    let mut handled = false;
    for file in files {
        let Some(path) = file.path() else {
            continue;
        };
        if BundleFormat::from_path(&path).is_some() {
            st.install_package_async(path);
            handled = true;
        } else if is_supported_media(&path) {
            st.import_media_file(path);
            handled = true;
        } else {
            st.toast(st.tr("home.drop_unsupported"), true);
        }
    }
    handled
}

fn is_supported_media(path: &Path) -> bool {
    matches!(
        MediaKind::from_path(path),
        MediaKind::Image | MediaKind::Video | MediaKind::Audio
    ) && path
        .extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "jpg" | "jpeg" | "png" | "gif" | "webp" | "mp4" | "mkv" | "webm" | "mp3" | "ogg" | "wav"
            )
        })
        .unwrap_or(false)
}

fn map_mouse_button(button: u32) -> Option<HostMouseButton> {
    match button {
        1 => Some(HostMouseButton::Left),
        2 => Some(HostMouseButton::Middle),
        3 => Some(HostMouseButton::Right),
        8 => Some(HostMouseButton::Aux1),
        9 => Some(HostMouseButton::Aux2),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct BBox {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl BBox {
    fn empty() -> Self {
        Self {
            x0: f64::INFINITY,
            y0: f64::INFINITY,
            x1: f64::NEG_INFINITY,
            y1: f64::NEG_INFINITY,
        }
    }

    fn is_empty(&self) -> bool {
        !(self.x0.is_finite() && self.y0.is_finite() && self.x1 > self.x0 && self.y1 > self.y0)
    }

    fn include_rect(&mut self, x0: f64, y0: f64, x1: f64, y1: f64) {
        self.x0 = self.x0.min(x0);
        self.y0 = self.y0.min(y0);
        self.x1 = self.x1.max(x1);
        self.y1 = self.y1.max(y1);
    }

    fn include_circle(&mut self, cx: f64, cy: f64, r: f64) {
        self.include_rect(cx - r, cy - r, cx + r, cy + r);
    }

    fn include_pill(&mut self, cr: Option<&Context>, cx: f64, cy: f64, text: &str, compact: bool) {
        let (w, h) = measure_pill_dims(cr, text, compact);
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        // Account for the 1.5 px matte keycap lip beneath the pill.
        self.include_rect(cx - w * 0.5, cy - h * 0.5, cx + w * 0.5, cy + h * 0.5 + 2.0);
    }

    fn include_segment(&mut self, x1: f64, y1: f64, x2: f64, y2: f64, margin: f64) {
        self.include_rect(
            x1.min(x2) - margin,
            y1.min(y2) - margin,
            x1.max(x2) + margin,
            y1.max(y2) + margin,
        );
    }

    fn padded_clamped(&self, pad: f64, max_w: f64, max_h: f64) -> Option<(f64, f64, f64, f64)> {
        if self.is_empty() {
            return None;
        }
        let x0 = (self.x0 - pad).clamp(0.0, max_w);
        let y0 = (self.y0 - pad).clamp(0.0, max_h);
        let x1 = (self.x1 + pad).clamp(0.0, max_w);
        let y1 = (self.y1 + pad).clamp(0.0, max_h);
        if x1 - x0 < 1.0 || y1 - y0 < 1.0 {
            None
        } else {
            Some((x0, y0, x1, y1))
        }
    }
}

fn measure_pill_dims(cr: Option<&Context>, text: &str, compact: bool) -> (f64, f64) {
    if text.is_empty() {
        return (0.0, 0.0);
    }
    let is_mouse = matches!(text, "LMB" | "RMB" | "MMB");
    let icon_w = if is_mouse { 12.0 } else { 0.0 };
    let pad_x = if compact { 6.0 } else { 8.0 };
    let h = if compact { 20.0 } else { 24.0 };
    let min_w = if compact { 22.0 } else { 28.0 };
    let text_w = cr
        .and_then(|c| {
            c.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
            c.set_font_size(if compact { 10.0 } else { 11.0 });
            c.text_extents(text).ok().map(|e| e.width().max(e.x_advance()))
        })
        .unwrap_or_else(|| text.chars().count() as f64 * if compact { 7.5 } else { 8.5 });
    let w = (text_w + icon_w + pad_x * 2.0).max(min_w);
    (w, h)
}

type HudSpriteSpec = (hud_imp::HudSpritePart, (f64, f64, f64, f64));
type HudColorRect = (Rect, gdk4::RGBA);

fn collect_control_sprite_specs(
    measure_cr: Option<&Context>,
    vp: &ViewportGeometry,
    item: &ControlItem,
    max_w: f64,
    max_h: f64,
) -> (Vec<HudSpriteSpec>, Vec<HudColorRect>) {
    use hud_imp::HudSpritePart;

    let mut parts = Vec::new();
    let mut color_rects = Vec::new();
    let content = vp.content_rect();
    if !item.overlay.visible || content.width <= 4.0 || content.height <= 4.0 {
        return (parts, color_rects);
    }
    let ox = item.overlay.offset_x as f64;
    let oy = item.overlay.offset_y as f64;
    let mut push_bbox = |part: HudSpritePart, bb: BBox| {
        if let Some(clamped) = bb.padded_clamped(HUD_SPRITE_PAD, max_w, max_h) {
            parts.push((part, clamped));
        }
    };

    match &item.kind {
        ControlKind::Tap { anchor, keys } => {
            let (x, y) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, x + ox, y + oy, &first_key(keys), false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::RepeatedTap {
            anchor,
            keys,
            count,
            repeat_until_release,
            ..
        } => {
            let (x, y) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let tag = if *repeat_until_release {
                format!("{} ∞", first_key(keys))
            } else {
                format!("{} ×{count}", first_key(keys))
            };
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, x + ox, y + oy, &tag, false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::DPad {
            center,
            radius,
            keys,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(34.0);
            let off = r * 0.68;
            let mut bb = BBox::empty();
            bb.include_circle(cx, cy, r);
            bb.include_pill(measure_cr, cx, cy - off, &first_key(&keys.up), true);
            bb.include_pill(measure_cr, cx, cy + off, &first_key(&keys.down), true);
            bb.include_pill(measure_cr, cx - off, cy, &first_key(&keys.left), true);
            bb.include_pill(measure_cr, cx + off, cy, &first_key(&keys.right), true);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::AimPanShoot {
            anchor,
            toggle_keys,
            fire,
            free_look,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let mut main_bb = BBox::empty();
            main_bb.include_circle(cx, cy, 17.0);
            main_bb.include_pill(
                measure_cr,
                cx + ox,
                cy + 29.0 + oy,
                &first_key(toggle_keys),
                true,
            );
            push_bbox(HudSpritePart::AimMain, main_bb);
            if let Some(f) = fire {
                if f.enabled {
                    if let Some(p) = f.anchor {
                        let (fx, fy) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                        let mut fbb = BBox::empty();
                        fbb.include_pill(measure_cr, fx, fy, &first_key(&f.keys), false);
                        push_bbox(HudSpritePart::AimFire, fbb);
                    }
                }
            }
            if let Some(fl) = free_look {
                if fl.enabled {
                    if let Some(p) = fl.anchor {
                        let (lx, ly) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                        let mut lbb = BBox::empty();
                        lbb.include_pill(measure_cr, lx, ly, &first_key(&fl.keys), true);
                        push_bbox(HudSpritePart::AimFreeLook, lbb);
                    }
                }
            }
        }
        ControlKind::FreeLook {
            anchor, hold_keys, ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let mut bb = BBox::empty();
            bb.include_circle(cx, cy, 17.0);
            bb.include_pill(
                measure_cr,
                cx + ox,
                cy + 27.0 + oy,
                &first_key(hold_keys),
                true,
            );
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::Swipe {
            start, end, keys, ..
        } => {
            let (x1, y1) = vp.norm_to_surface_px(start.x as f64, start.y as f64);
            let (x2, y2) = vp.norm_to_surface_px(
                end.x.clamp(0.0, 100.0) as f64,
                end.y.clamp(0.0, 100.0) as f64,
            );
            let mut bb = BBox::empty();
            bb.include_segment(x1, y1, x2, y2, 10.0);
            let label = first_key(keys);
            if !label.is_empty() {
                bb.include_pill(measure_cr, x2 + ox, y2 + oy, &label, false);
            }
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::Zoom {
            center,
            spread_a,
            spread_b,
            keys_in,
            keys_out,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let (ax, ay) = vp.norm_to_surface_px(spread_a.x as f64, spread_a.y as f64);
            let (bx, by) = vp.norm_to_surface_px(spread_b.x as f64, spread_b.y as f64);
            let label = format!("{} / {}", first_key(keys_in), first_key(keys_out));
            let mut bb = BBox::empty();
            bb.include_segment(cx, cy, ax, ay, 10.0);
            bb.include_segment(cx, cy, bx, by, 10.0);
            bb.include_pill(measure_cr, cx + ox, cy + oy, &label, false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::MobaDPad {
            center,
            radius,
            hero_origin,
            move_keys,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let (hx, hy) = vp.norm_to_surface_px(hero_origin.x as f64, hero_origin.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(28.0);
            let mut bb = BBox::empty();
            bb.include_circle(cx, cy, r);
            bb.include_pill(measure_cr, cx + ox, cy + oy, &first_key(move_keys), false);
            push_bbox(HudSpritePart::Full, bb);
            let mut line_bb = BBox::empty();
            line_bb.include_segment(cx, cy, hx, hy, 4.0);
            push_bbox(HudSpritePart::MobaDPadLine, line_bb);
        }
        ControlKind::MobaSkillPad {
            anchor,
            radius,
            keys,
            cancel,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(22.0);
            let mut main_bb = BBox::empty();
            main_bb.include_circle(cx, cy, r);
            main_bb.include_pill(measure_cr, cx + ox, cy + oy, &first_key(keys), false);
            push_bbox(HudSpritePart::MobaSkillMain, main_bb);
            if let Some(cn) = cancel {
                if cn.enabled {
                    if let Some(p) = cn.anchor {
                        let (kx, ky) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                        let mut cbb = BBox::empty();
                        cbb.include_pill(measure_cr, kx, ky, &first_key(&cn.keys), true);
                        push_bbox(HudSpritePart::MobaSkillCancel, cbb);
                    }
                }
            }
        }
        ControlKind::Rotate {
            center,
            radius,
            keys_cw,
            keys_ccw,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(22.0);
            let txt = format!("↻{} ↺{}", first_key(keys_cw), first_key(keys_ccw));
            let mut bb = BBox::empty();
            bb.include_circle(cx, cy, r);
            bb.include_pill(measure_cr, cx + ox, cy + oy, &txt, false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::EdgeScroll {
            center,
            margin_x_pct,
            margin_y_pct,
            enabled,
            ..
        } => {
            if !enabled {
                return (parts, color_rects);
            }
            let mx = ((*margin_x_pct as f64 / 100.0) * content.width) as f32;
            let my = ((*margin_y_pct as f64 / 100.0) * content.height) as f32;
            let cx0 = content.x as f32;
            let cy0 = content.y as f32;
            let cw = content.width as f32;
            let ch = content.height as f32;
            if mx > 0.0 && ch > 0.0 {
                color_rects.push((Rect::new(cx0, cy0, mx, ch), EDGE_SCROLL_STRIP_COLOR));
                color_rects.push((Rect::new(cx0 + cw - mx, cy0, mx, ch), EDGE_SCROLL_STRIP_COLOR));
            }
            if my > 0.0 && cw > 0.0 {
                color_rects.push((Rect::new(cx0, cy0, cw, my), EDGE_SCROLL_STRIP_COLOR));
                color_rects.push((Rect::new(cx0, cy0 + ch - my, cw, my), EDGE_SCROLL_STRIP_COLOR));
            }
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, cx + ox, cy + oy, "EDGE", false);
            push_bbox(HudSpritePart::EdgeScrollPill, bb);
        }
        ControlKind::Scroll { anchor, .. } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, cx + ox, cy + oy + 34.0, "SCR", true);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::Tilt { anchor, keys, .. } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let txt = format!("{}/{}", first_key(&keys.left), first_key(&keys.right));
            let mut bb = BBox::empty();
            bb.include_circle(cx, cy, 20.0);
            bb.include_pill(measure_cr, cx + ox, cy + oy, &txt, false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::Script { anchor, keys, .. } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let txt = format!("{{}} {}", first_key(keys));
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, cx + ox, cy + oy, &txt, false);
            push_bbox(HudSpritePart::Full, bb);
        }
        ControlKind::GamepadBinding {
            anchor,
            gamepad_button,
            ..
        } => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let mut bb = BBox::empty();
            bb.include_pill(measure_cr, cx + ox, cy + oy, &short_token(gamepad_button), false);
            push_bbox(HudSpritePart::Full, bb);
        }
    }

    (parts, color_rects)
}

fn draw_hud_control_part(
    cr: &Context,
    vp: &ViewportGeometry,
    item: &ControlItem,
    part: hud_imp::HudSpritePart,
    active: bool,
    aim_locked: bool,
) {
    use hud_imp::HudSpritePart;

    let alpha = 1.0;
    let content = vp.content_rect();
    if content.width <= 4.0 || content.height <= 4.0 {
        return;
    }
    let ox = item.overlay.offset_x as f64;
    let oy = item.overlay.offset_y as f64;

    match (&item.kind, part) {
        (ControlKind::Tap { anchor, keys }, _) => {
            let (x, y) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_pill(cr, x + ox, y + oy, &first_key(keys), active, alpha);
        }
        (
            ControlKind::RepeatedTap {
                anchor,
                keys,
                count,
                repeat_until_release,
                ..
            },
            _,
        ) => {
            let (x, y) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let tag = if *repeat_until_release {
                format!("{} ∞", first_key(keys))
            } else {
                format!("{} ×{count}", first_key(keys))
            };
            draw_pill(cr, x + ox, y + oy, &tag, active, alpha);
        }
        (
            ControlKind::DPad {
                center,
                radius,
                keys,
                ..
            },
            _,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(34.0);
            draw_dpad_compass(cr, cx, cy, r, active, alpha);
            let off = r * 0.68;
            draw_pill_compact(cr, cx, cy - off, &first_key(&keys.up), active, alpha);
            draw_pill_compact(cr, cx, cy + off, &first_key(&keys.down), active, alpha);
            draw_pill_compact(cr, cx - off, cy, &first_key(&keys.left), active, alpha);
            draw_pill_compact(cr, cx + off, cy, &first_key(&keys.right), active, alpha);
        }
        (
            ControlKind::AimPanShoot {
                anchor,
                toggle_keys,
                ..
            },
            HudSpritePart::AimMain,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_reticle(cr, cx, cy, 17.0, active || aim_locked, alpha);
            draw_pill_compact(
                cr,
                cx + ox,
                cy + 29.0 + oy,
                &first_key(toggle_keys),
                aim_locked,
                alpha,
            );
        }
        (ControlKind::AimPanShoot { fire: Some(f), .. }, HudSpritePart::AimFire) => {
            if f.enabled {
                if let Some(p) = f.anchor {
                    let (fx, fy) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                    draw_pill_accent(
                        cr,
                        fx,
                        fy,
                        &first_key(&f.keys),
                        active,
                        (0.91, 0.60, 0.16),
                        alpha,
                    );
                }
            }
        }
        (
            ControlKind::AimPanShoot {
                free_look: Some(fl),
                ..
            },
            HudSpritePart::AimFreeLook,
        ) => {
            if fl.enabled {
                if let Some(p) = fl.anchor {
                    let (lx, ly) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                    draw_pill_compact(cr, lx, ly, &first_key(&fl.keys), active, alpha);
                }
            }
        }
        (ControlKind::FreeLook { anchor, hold_keys, .. }, _) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_ring(cr, cx, cy, 17.0, active, alpha, true);
            draw_pill_compact(cr, cx + ox, cy + 27.0 + oy, &first_key(hold_keys), active, alpha);
        }
        (ControlKind::Swipe { start, end, keys, .. }, _) => {
            let (x1, y1) = vp.norm_to_surface_px(start.x as f64, start.y as f64);
            let (x2, y2) = vp.norm_to_surface_px(
                end.x.clamp(0.0, 100.0) as f64,
                end.y.clamp(0.0, 100.0) as f64,
            );
            draw_arrow(cr, x1, y1, x2, y2, active, alpha);
            let label = first_key(keys);
            if !label.is_empty() {
                draw_pill(cr, x2 + ox, y2 + oy, &label, active, alpha);
            }
        }
        (
            ControlKind::Zoom {
                center,
                spread_a,
                spread_b,
                keys_in,
                keys_out,
                ..
            },
            _,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let (ax, ay) = vp.norm_to_surface_px(spread_a.x as f64, spread_a.y as f64);
            let (bx, by) = vp.norm_to_surface_px(spread_b.x as f64, spread_b.y as f64);
            draw_arrow(cr, cx, cy, ax, ay, active, alpha * 0.80);
            draw_arrow(cr, cx, cy, bx, by, active, alpha * 0.80);
            let label = format!("{} / {}", first_key(keys_in), first_key(keys_out));
            draw_pill(cr, cx + ox, cy + oy, &label, active, alpha);
        }
        (
            ControlKind::MobaDPad {
                center,
                hero_origin,
                ..
            },
            HudSpritePart::MobaDPadLine,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let (hx, hy) = vp.norm_to_surface_px(hero_origin.x as f64, hero_origin.y as f64);
            draw_dashed_line(cr, cx, cy, hx, hy, alpha * 0.45);
        }
        (
            ControlKind::MobaDPad {
                center,
                radius,
                move_keys,
                ..
            },
            _,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let r = ((*radius as f64 / 100.0) * content.width.min(content.height)).max(28.0);
            draw_dpad_compass(cr, cx, cy, r, active, alpha);
            draw_pill(cr, cx + ox, cy + oy, &first_key(move_keys), active, alpha);
        }
        (
            ControlKind::MobaSkillPad {
                anchor,
                radius,
                keys,
                ..
            },
            HudSpritePart::MobaSkillMain,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let r = (*radius as f64 / 100.0) * content.width.min(content.height);
            draw_ring(cr, cx, cy, r.max(22.0), active, alpha, true);
            draw_pill(cr, cx + ox, cy + oy, &first_key(keys), active, alpha);
        }
        (ControlKind::MobaSkillPad { cancel: Some(cn), .. }, HudSpritePart::MobaSkillCancel) => {
            if cn.enabled {
                if let Some(p) = cn.anchor {
                    let (kx, ky) = vp.norm_to_surface_px(p.x as f64, p.y as f64);
                    draw_pill_compact(cr, kx, ky, &first_key(&cn.keys), false, alpha * 0.85);
                }
            }
        }
        (
            ControlKind::Rotate {
                center,
                radius,
                keys_cw,
                keys_ccw,
                ..
            },
            _,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            let r = (*radius as f64 / 100.0) * content.width.min(content.height);
            draw_ring(cr, cx, cy, r.max(22.0), active, alpha, true);
            let txt = format!("↻{} ↺{}", first_key(keys_cw), first_key(keys_ccw));
            draw_pill(cr, cx + ox, cy + oy, &txt, active, alpha);
        }
        (ControlKind::EdgeScroll { center, .. }, HudSpritePart::EdgeScrollPill) => {
            let (cx, cy) = vp.norm_to_surface_px(center.x as f64, center.y as f64);
            draw_pill(cr, cx + ox, cy + oy, "EDGE", active, alpha);
        }
        (ControlKind::Scroll { anchor, .. }, _) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_pill_compact(cr, cx + ox, cy + oy + 34.0, "SCR", active, alpha);
        }
        (ControlKind::Tilt { anchor, keys, .. }, _) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_ring(cr, cx, cy, 20.0, active, alpha, true);
            let txt = format!("{}/{}", first_key(&keys.left), first_key(&keys.right));
            draw_pill(cr, cx + ox, cy + oy, &txt, active, alpha);
        }
        (ControlKind::Script { anchor, keys, .. }, _) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            let txt = format!("{{}} {}", first_key(keys));
            draw_pill(cr, cx + ox, cy + oy, &txt, active, alpha);
        }
        (
            ControlKind::GamepadBinding {
                anchor,
                gamepad_button,
                ..
            },
            _,
        ) => {
            let (cx, cy) = vp.norm_to_surface_px(anchor.x as f64, anchor.y as f64);
            draw_pill(cr, cx + ox, cy + oy, &short_token(gamepad_button), active, alpha);
        }
        _ => {}
    }
}

fn rasterize_hud_sprite_part(
    sprite: &hud_imp::CachedHudSprite,
    scale: f64,
    vp: &ViewportGeometry,
    item: &ControlItem,
    active: bool,
    aim_locked: bool,
) -> Option<Texture> {
    let img = cairo::ImageSurface::create(cairo::Format::ARgb32, sprite.px_w, sprite.px_h).ok()?;
    let cr = Context::new(&img).ok()?;
    cr.scale(scale, scale);
    cr.translate(-sprite.origin_x, -sprite.origin_y);
    draw_hud_control_part(&cr, vp, item, sprite.part, active, aim_locked);
    drop(cr);
    img.flush();
    let stride = img.stride() as usize;
    let data = img.take_data().ok()?;
    let bytes = glib::Bytes::from_owned(data);
    let tex = MemoryTexture::new(
        sprite.px_w,
        sprite.px_h,
        MemoryFormat::B8g8r8a8Premultiplied,
        &bytes,
        stride,
    );
    Some(tex.upcast::<Texture>())
}

fn build_hud_sprites(
    w: f64,
    h: f64,
    scale: f64,
    vp: &ViewportGeometry,
    scheme: &ControlScheme,
) -> (Vec<hud_imp::CachedHudSprite>, Vec<(Rect, gdk4::RGBA)>) {
    let measure_surf = cairo::ImageSurface::create(cairo::Format::ARgb32, 1, 1).ok();
    let measure_cr = measure_surf
        .as_ref()
        .and_then(|s| Context::new(s).ok());

    let mut sprites = Vec::with_capacity(scheme.controls.len() + 2);
    let mut color_rects = Vec::new();
    for (control_idx, item) in scheme.controls.iter().enumerate() {
        let (parts, rects) =
            collect_control_sprite_specs(measure_cr.as_ref(), vp, item, w, h);
        color_rects.extend(rects);
        for (part, (x0, y0, x1, y1)) in parts {
            let px_x0 = (x0 * scale).floor();
            let px_y0 = (y0 * scale).floor();
            let px_x1 = (x1 * scale).ceil();
            let px_y1 = (y1 * scale).ceil();
            let px_w = (px_x1 - px_x0).max(1.0) as i32;
            let px_h = (px_y1 - px_y0).max(1.0) as i32;
            let origin_x = px_x0 / scale;
            let origin_y = px_y0 / scale;
            let rect = Rect::new(
                origin_x as f32,
                origin_y as f32,
                (px_w as f64 / scale) as f32,
                (px_h as f64 / scale) as f32,
            );
            let mut sprite = hud_imp::CachedHudSprite {
                control_idx,
                part,
                rect,
                px_w,
                px_h,
                origin_x,
                origin_y,
                inactive_tex: None,
                active_tex: None,
                aim_locked_tex: None,
            };
            if !matches!(part, hud_imp::HudSpritePart::MobaDPadLine) {
                sprite.inactive_tex =
                    rasterize_hud_sprite_part(&sprite, scale, vp, item, false, false);
            }
            sprites.push(sprite);
        }
    }
    (sprites, color_rects)
}

pub fn control_anchor(item: &ControlKind) -> Point2D {
    match item {
        ControlKind::Tap { anchor, .. }
        | ControlKind::RepeatedTap { anchor, .. }
        | ControlKind::AimPanShoot { anchor, .. }
        | ControlKind::FreeLook { anchor, .. }
        | ControlKind::MobaSkillPad { anchor, .. }
        | ControlKind::Scroll { anchor, .. }
        | ControlKind::Tilt { anchor, .. }
        | ControlKind::Script { anchor, .. }
        | ControlKind::GamepadBinding { anchor, .. } => *anchor,
        ControlKind::DPad { center, .. }
        | ControlKind::Zoom { center, .. }
        | ControlKind::MobaDPad { center, .. }
        | ControlKind::Rotate { center, .. }
        | ControlKind::EdgeScroll { center, .. } => *center,
        ControlKind::Swipe { start, .. } => *start,
    }
}

fn first_key(keys: &[String]) -> String {
    keys.first().map(|s| short_token(s)).unwrap_or_default()
}

pub fn short_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let canon = canonicalize_binding_token(trimmed);
    match canon.to_ascii_lowercase().as_str() {
        "" => String::new(),
        "mouse:left" | "mouseleft" => "LMB".to_string(),
        "mouse:right" | "mouseright" => "RMB".to_string(),
        "mouse:middle" | "mousemiddle" => "MMB".to_string(),
        "mouse:x1" => "MB4".to_string(),
        "mouse:x2" => "MB5".to_string(),
        "mouse:wheel_up" => "WH+".to_string(),
        "mouse:wheel_down" => "WH-".to_string(),
        "arrowup" => "UP".to_string(),
        "arrowdown" => "DN".to_string(),
        "arrowleft" => "LT".to_string(),
        "arrowright" => "RT".to_string(),
        "space" => "SPC".to_string(),
        "backspace" => "BKSP".to_string(),
        "escape" => "ESC".to_string(),
        "enter" | "return" => "ENT".to_string(),
        "delete" => "DEL".to_string(),
        "insert" => "INS".to_string(),
        "pageup" => "PGUP".to_string(),
        "pagedown" => "PGDN".to_string(),
        "capslock" => "CAPS".to_string(),
        "shiftleft" | "shiftright" | "shift" => "SHF".to_string(),
        "controlleft" | "controlright" | "ctrl" => "CTL".to_string(),
        "altleft" | "altright" | "alt" => "ALT".to_string(),
        "bracketleft" => "[".to_string(),
        "bracketright" => "]".to_string(),
        "backquote" => "`".to_string(),
        "minus" => "-".to_string(),
        "equal" => "=".to_string(),
        "semicolon" => ";".to_string(),
        "quote" => "'".to_string(),
        "backslash" => "\\".to_string(),
        "comma" => ",".to_string(),
        "period" => ".".to_string(),
        "slash" => "/".to_string(),
        "numpadadd" => "N+".to_string(),
        "numpadsubtract" => "N-".to_string(),
        "numpadmultiply" => "N*".to_string(),
        "numpaddivide" => "N/".to_string(),
        "numpadenter" => "NENT".to_string(),
        "numpaddecimal" => "N.".to_string(),
        other if other.len() == 7 && other.starts_with("numpad") && other.as_bytes()[6].is_ascii_digit() => {
            format!("N{}", &other[6..])
        }
        other if other.len() == 6 && other.starts_with("digit") && other.as_bytes()[5].is_ascii_digit() => {
            other[5..].to_string()
        }
        other if other.len() == 4 && other.starts_with("key") && other.as_bytes()[3].is_ascii_alphabetic() => {
            other[3..].to_ascii_uppercase()
        }
        other if other.starts_with("gamepad:") => {
            other.trim_start_matches("gamepad:").to_ascii_uppercase()
        }
        _ => canon.to_ascii_uppercase(),
    }
}

pub fn draw_pill_capturing(cr: &Context, cx: f64, cy: f64, text: &str) {
    let display = if text.is_empty() { "..." } else { text };
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(11.0);
    let extents = match cr.text_extents(display) {
        Ok(e) => e,
        Err(_) => return,
    };
    let pad_x = 9.0;
    let h = 24.0;
    let w = (extents.width() + pad_x * 2.0).max(34.0);
    let x = cx - w * 0.5;
    let y = cy - h * 0.5;
    let r = 8.0;

    cr.new_path();
    rounded_rect(cr, x - 3.0, y - 3.0, w + 6.0, h + 6.0, r + 2.5);
    cr.set_source_rgba(0.32, 0.72, 1.0, 0.45);
    cr.set_line_width(2.0);
    let _ = cr.stroke();

    cr.new_path();
    rounded_rect(cr, x, y, w, h, r);
    cr.set_source_rgba(0.16, 0.44, 0.86, 0.96);
    let _ = cr.fill_preserve();
    cr.set_source_rgba(0.97, 0.99, 1.0, 0.98);
    cr.set_line_width(2.0);
    let _ = cr.stroke();
    cr.new_path();

    let text_x = x + (w - extents.width()) * 0.5 - extents.x_bearing();
    cr.set_source_rgba(1.0, 1.0, 1.0, 1.0);
    cr.move_to(text_x, cy + extents.height() * 0.5 - 0.5);
    let _ = cr.show_text(display);
    cr.new_path();
}

struct PillStyle {
    active: bool,
    accent: Option<(f64, f64, f64)>,
    compact: bool,
    alpha: f64,
}

pub fn draw_pill(cr: &Context, cx: f64, cy: f64, text: &str, active: bool, alpha: f64) {
    draw_pill_inner(
        cr,
        cx,
        cy,
        text,
        PillStyle {
            active,
            accent: None,
            compact: false,
            alpha,
        },
    );
}

pub fn draw_pill_compact(cr: &Context, cx: f64, cy: f64, text: &str, active: bool, alpha: f64) {
    draw_pill_inner(
        cr,
        cx,
        cy,
        text,
        PillStyle {
            active,
            accent: None,
            compact: true,
            alpha,
        },
    );
}

pub fn draw_pill_accent(
    cr: &Context,
    cx: f64,
    cy: f64,
    text: &str,
    active: bool,
    accent: (f64, f64, f64),
    alpha: f64,
) {
    draw_pill_inner(
        cr,
        cx,
        cy,
        text,
        PillStyle {
            active,
            accent: Some(accent),
            compact: false,
            alpha,
        },
    );
}

fn draw_pill_inner(cr: &Context, cx: f64, cy: f64, text: &str, style: PillStyle) {
    if text.is_empty() {
        return;
    }
    let alpha = style.alpha;
    let font_size = if style.compact { 10.0 } else { 11.0 };
    cr.select_font_face("Sans", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(font_size);
    let extents = match cr.text_extents(text) {
        Ok(e) => e,
        Err(_) => return,
    };
    let is_mouse = matches!(text, "LMB" | "RMB" | "MMB");
    let icon_w = if is_mouse { 12.0 } else { 0.0 };
    let pad_x = if style.compact { 6.0 } else { 8.0 };
    let h = if style.compact { 20.0 } else { 24.0 };
    let w = (extents.width() + icon_w + pad_x * 2.0).max(if style.compact { 22.0 } else { 28.0 });
    let x = cx - w * 0.5;
    let y = cy - h * 0.5;
    let r = if style.compact { 6.0 } else { 8.0 };

    // Subtle matte keycap lip beneath pill so badges read cleanly over bright sky or snow.
    cr.new_path();
    rounded_rect(cr, x, y + 1.5, w, h, r);
    cr.set_source_rgba(0.03, 0.04, 0.06, 0.55 * alpha);
    let _ = cr.fill();

    cr.new_path();
    rounded_rect(cr, x, y, w, h, r);
    if style.active {
        let (ar, ag, ab) = style.accent.unwrap_or((0.23, 0.56, 0.92));
        cr.set_source_rgba(ar, ag, ab, 0.92 * alpha);
    } else if let Some((ar, ag, ab)) = style.accent {
        cr.set_source_rgba(0.11, 0.13, 0.17, 0.86 * alpha);
        let _ = cr.fill_preserve();
        cr.set_source_rgba(ar, ag, ab, 0.90 * alpha);
        cr.set_line_width(1.6);
        let _ = cr.stroke();
        cr.new_path();
        draw_pill_label_and_icon(cr, (x, w, cy), text, is_mouse, extents, alpha);
        return;
    } else {
        cr.set_source_rgba(0.10, 0.12, 0.16, 0.84 * alpha);
    }
    let _ = cr.fill_preserve();
    if style.active {
        cr.set_source_rgba(0.95, 0.97, 1.0, 0.95 * alpha);
    } else {
        cr.set_source_rgba(0.93, 0.95, 0.97, 0.30 * alpha);
    }
    cr.set_line_width(1.25);
    let _ = cr.stroke();
    cr.new_path();

    draw_pill_label_and_icon(cr, (x, w, cy), text, is_mouse, extents, alpha);
}

fn draw_pill_label_and_icon(
    cr: &Context,
    rect: (f64, f64, f64),
    text: &str,
    is_mouse: bool,
    extents: cairo::TextExtents,
    alpha: f64,
) {
    let (x, w, cy) = rect;
    let text_x = if is_mouse {
        let content_w = 12.0 + extents.width();
        let start_x = x + (w - content_w) * 0.5;
        draw_mini_mouse_glyph(cr, start_x + 4.0, cy, text, alpha);
        start_x + 12.0 - extents.x_bearing()
    } else {
        x + (w - extents.width()) * 0.5 - extents.x_bearing()
    };
    cr.set_source_rgba(0.97, 0.98, 1.0, 0.96 * alpha);
    cr.move_to(text_x, cy + extents.height() * 0.5 - 0.5);
    let _ = cr.show_text(text);
    cr.new_path();
}

fn draw_mini_mouse_glyph(cr: &Context, mx: f64, my: f64, token: &str, alpha: f64) {
    let mw = 8.0;
    let mh = 11.0;
    let x = mx - mw * 0.5;
    let y = my - mh * 0.5;
    cr.new_path();
    rounded_rect(cr, x, y, mw, mh, 3.5);
    cr.set_source_rgba(0.95, 0.97, 1.0, 0.80 * alpha);
    cr.set_line_width(1.0);
    let _ = cr.stroke();
    cr.new_path();
    if token == "LMB" {
        cr.rectangle(x + 1.0, y + 1.0, mw * 0.5 - 1.2, mh * 0.42);
        let _ = cr.fill();
    } else if token == "RMB" {
        cr.rectangle(x + mw * 0.5 + 0.2, y + 1.0, mw * 0.5 - 1.2, mh * 0.42);
        let _ = cr.fill();
    } else {
        cr.rectangle(mx - 1.0, y + 1.5, 2.0, 3.2);
        let _ = cr.fill();
    }
    cr.new_path();
}

pub fn draw_dpad_compass(cr: &Context, cx: f64, cy: f64, radius: f64, active: bool, alpha: f64) {
    cr.save().ok();
    cr.new_path();
    cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
    if active {
        cr.set_source_rgba(0.23, 0.56, 0.92, 0.16 * alpha);
    } else {
        cr.set_source_rgba(0.08, 0.10, 0.14, 0.28 * alpha);
    }
    let _ = cr.fill_preserve();
    cr.set_source_rgba(
        if active { 0.23 } else { 0.94 },
        if active { 0.56 } else { 0.96 },
        if active { 0.92 } else { 0.98 },
        if active { 0.78 } else { 0.34 } * alpha,
    );
    cr.set_line_width(1.4);
    let _ = cr.stroke();

    // Subtle cardinal ticks + center nub.
    let inner = radius * 0.26;
    let outer = radius * 0.40;
    cr.set_source_rgba(0.95, 0.97, 1.0, 0.28 * alpha);
    cr.set_line_width(1.2);
    for (dx, dy) in [(0.0, -1.0), (0.0, 1.0), (-1.0, 0.0), (1.0, 0.0)] {
        cr.new_path();
        cr.move_to(cx + dx * inner, cy + dy * inner);
        cr.line_to(cx + dx * outer, cy + dy * outer);
        let _ = cr.stroke();
    }
    cr.new_path();
    cr.arc(cx, cy, 4.0, 0.0, std::f64::consts::TAU);
    cr.set_source_rgba(0.95, 0.97, 1.0, 0.48 * alpha);
    let _ = cr.fill();
    cr.new_path();
    cr.restore().ok();
}

fn draw_ring(cr: &Context, cx: f64, cy: f64, radius: f64, active: bool, alpha: f64, dashed: bool) {
    cr.save().ok();
    cr.new_path();
    if dashed {
        cr.set_dash(&[5.0, 4.0], 0.0);
    }
    cr.arc(cx, cy, radius, 0.0, std::f64::consts::TAU);
    if active {
        cr.set_source_rgba(0.23, 0.56, 0.92, 0.20 * alpha);
    } else {
        cr.set_source_rgba(0.08, 0.10, 0.14, 0.26 * alpha);
    }
    let _ = cr.fill_preserve();
    cr.set_source_rgba(
        if active { 0.23 } else { 0.95 },
        if active { 0.56 } else { 0.97 },
        if active { 0.92 } else { 1.0 },
        if active { 0.85 } else { 0.36 } * alpha,
    );
    cr.set_line_width(1.4);
    let _ = cr.stroke();
    cr.new_path();
    cr.restore().ok();
}

pub fn draw_reticle(cr: &Context, cx: f64, cy: f64, radius: f64, active: bool, alpha: f64) {
    draw_ring(cr, cx, cy, radius, active, alpha, false);
    cr.set_source_rgba(
        if active { 0.23 } else { 0.95 },
        if active { 0.56 } else { 0.97 },
        if active { 0.92 } else { 1.0 },
        0.92 * alpha,
    );
    cr.set_line_width(1.6);
    for (dx, dy) in [(-1.0, 0.0), (1.0, 0.0), (0.0, -1.0), (0.0, 1.0)] {
        cr.new_path();
        cr.move_to(cx + dx * (radius - 5.5), cy + dy * (radius - 5.5));
        cr.line_to(cx + dx * (radius - 1.0), cy + dy * (radius - 1.0));
        let _ = cr.stroke();
    }
    cr.new_path();
    cr.arc(cx, cy, 2.2, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
    cr.new_path();
}

fn draw_arrow(cr: &Context, x1: f64, y1: f64, x2: f64, y2: f64, active: bool, alpha: f64) {
    let dx = x2 - x1;
    let dy = y2 - y1;
    let len = (dx * dx + dy * dy).sqrt();
    if len < 4.0 {
        return;
    }
    let ux = dx / len;
    let uy = dy / len;
    cr.new_path();
    cr.set_source_rgba(
        if active { 0.23 } else { 0.95 },
        if active { 0.56 } else { 0.97 },
        if active { 0.92 } else { 1.0 },
        0.72 * alpha,
    );
    cr.set_line_width(2.0);
    cr.set_line_cap(cairo::LineCap::Round);
    cr.move_to(x1, y1);
    cr.line_to(x2, y2);
    let _ = cr.stroke();
    let ah = 8.0;
    cr.new_path();
    cr.move_to(x2, y2);
    cr.line_to(x2 - ux * ah - uy * ah * 0.5, y2 - uy * ah + ux * ah * 0.5);
    cr.move_to(x2, y2);
    cr.line_to(x2 - ux * ah + uy * ah * 0.5, y2 - uy * ah - ux * ah * 0.5);
    let _ = cr.stroke();
    cr.new_path();
}

fn draw_dashed_line(cr: &Context, x1: f64, y1: f64, x2: f64, y2: f64, alpha: f64) {
    cr.save().ok();
    cr.new_path();
    cr.set_dash(&[4.0, 4.0], 0.0);
    cr.set_source_rgba(0.95, 0.97, 1.0, alpha);
    cr.set_line_width(1.2);
    cr.move_to(x1, y1);
    cr.line_to(x2, y2);
    let _ = cr.stroke();
    cr.new_path();
    cr.restore().ok();
}

fn rounded_rect(cr: &Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let rad = r.min(w * 0.5).min(h * 0.5);
    cr.new_sub_path();
    cr.arc(x + w - rad, y + rad, rad, -std::f64::consts::FRAC_PI_2, 0.0);
    cr.arc(x + w - rad, y + h - rad, rad, 0.0, std::f64::consts::FRAC_PI_2);
    cr.arc(x + rad, y + h - rad, rad, std::f64::consts::FRAC_PI_2, std::f64::consts::PI);
    cr.arc(x + rad, y + rad, rad, std::f64::consts::PI, 3.0 * std::f64::consts::FRAC_PI_2);
    cr.close_path();
}

fn select_hud_fps(
    eco_active: bool,
    guest_dbus_fps: Option<f64>,
    presented_fps: f64,
    drain_fps: f64,
) -> f64 {
    if !eco_active {
        if let Some(fps) = guest_dbus_fps {
            if fps > 0.0 {
                return fps;
            }
        }
    }
    if presented_fps > 0.0 {
        presented_fps
    } else {
        drain_fps
    }
}

#[cfg(test)]
mod tests {
    use super::{
        collect_control_sprite_specs, compute_letterbox_strips, compute_timing_percentiles,
        select_hud_fps, short_token, DMABUF_CACHE_CAPACITY, FRAME_DRAIN_PRIORITY_RAW,
    };
    use gtk4::glib;
    use qp_core::keymap::{
        ControlItem, ControlKind, ExclusiveConfig, OverlayConfig, Point2D, RecenterConfig,
        SubActionPoint,
    };
    use qp_core::models::LocalizedText;
    use qp_input::sink::ViewportGeometry;

    #[test]
    fn dmabuf_cache_and_frame_pump_priority_invariants() {
        assert_eq!(DMABUF_CACHE_CAPACITY, 16);
        // GLib priority uses smaller numbers for higher urgency; GDK_PRIORITY_REDRAW is 120.
        let drain_prio = glib::Priority::from(FRAME_DRAIN_PRIORITY_RAW);
        assert!(drain_prio < glib::Priority::from(120));
        assert!(drain_prio > glib::Priority::DEFAULT);
    }

    #[test]
    fn letterbox_strips_draw_only_exposed_margins_without_video_overdraw() {
        // Fullscreen video: 0 strips.
        let (_, n_full) = compute_letterbox_strips(1600.0, 900.0, 0.0, 0.0, 1600.0, 900.0);
        assert_eq!(n_full, 0);

        // Pillarbox (left + right): exactly 2 strips covering only the side bars.
        let (p_strips, n_p) = compute_letterbox_strips(1920.0, 1080.0, 160.0, 0.0, 1600.0, 1080.0);
        assert_eq!(n_p, 2);
        assert_eq!(p_strips[0].x(), 0.0);
        assert_eq!(p_strips[0].width(), 160.0);
        assert_eq!(p_strips[0].height(), 1080.0);
        assert_eq!(p_strips[1].x(), 1760.0);
        assert_eq!(p_strips[1].width(), 160.0);

        // Letterbox (top + bottom): exactly 2 strips covering only top/bottom bars.
        let (l_strips, n_l) = compute_letterbox_strips(1600.0, 1000.0, 0.0, 50.0, 1600.0, 900.0);
        assert_eq!(n_l, 2);
        assert_eq!(l_strips[0].y(), 0.0);
        assert_eq!(l_strips[0].height(), 50.0);
        assert_eq!(l_strips[1].y(), 950.0);
        assert_eq!(l_strips[1].height(), 50.0);

        // Centered inset (e.g. shake or dual-axis margin): 4 non-overlapping strips.
        let (all_strips, n_all) =
            compute_letterbox_strips(1600.0, 900.0, 10.0, 20.0, 1580.0, 860.0);
        assert_eq!(n_all, 4);
        let strip_area: f32 = all_strips[..n_all]
            .iter()
            .map(|r| r.width() * r.height())
            .sum();
        assert!((strip_area - (1600.0 * 900.0 - 1580.0 * 860.0)).abs() < 1.0);
    }

    #[test]
    fn hud_control_sprite_bounds_are_compact_and_split_distant_subanchors() {
        let vp = ViewportGeometry::new(1600, 900);
        let aim = ControlItem {
            id: "aim".to_string(),
            category: "aim".to_string(),
            label: LocalizedText::new("Aim", "Aim"),
            overlay: OverlayConfig::default(),
            exclusive: ExclusiveConfig::default(),
            note: None,
            kind: ControlKind::AimPanShoot {
                anchor: Point2D::new(60.0, 50.0),
                toggle_keys: vec!["F1".to_string()],
                suspend_keys: Vec::new(),
                sensitivity_x: 1.0,
                sensitivity_ratio_y: 1.0,
                mouse_acceleration: false,
                recenter: RecenterConfig::default(),
                fire: Some(SubActionPoint {
                    enabled: true,
                    anchor: Some(Point2D::new(88.0, 82.0)),
                    keys: vec!["mouse:left".to_string()],
                }),
                free_look: None,
                ads_modifier: None,
                gamepad_stick: None,
                gamepad_sensitivity: 1.0,
                auto_disable: false,
            },
        };
        let (parts, rects) = collect_control_sprite_specs(None, &vp, &aim, 1600.0, 900.0);
        assert_eq!(parts.len(), 2, "AimPanShoot with fire must split into 2 compact sprites");
        assert!(rects.is_empty());
        let total_sprite_px: f64 = parts
            .iter()
            .map(|(_, (x0, y0, x1, y1))| (x1 - x0) * (y1 - y0))
            .sum();
        let full_vp_px = 1600.0 * 900.0;
        assert!(
            total_sprite_px < full_vp_px * 0.02,
            "compact per-control sprites should be <2% of full viewport area, got {total_sprite_px}"
        );
    }

    #[test]
    fn short_token_formats_common_keys() {
        assert_eq!(short_token("Digit1"), "1");
        assert_eq!(short_token("Digit4"), "4");
        assert_eq!(short_token("KeyW"), "W");
        assert_eq!(short_token("Backspace"), "BKSP");
        assert_eq!(short_token("Space"), "SPC");
        assert_eq!(short_token("Mouse:Left"), "LMB");
        assert_eq!(short_token("mouse:middle"), "MMB");
        assert_eq!(short_token("mouse:wheel_up"), "WH+");
        assert_eq!(short_token("ArrowUp"), "UP");
        assert_eq!(short_token("BracketRight"), "]");
        assert_eq!(short_token("Cyrillic_hardsign"), "]");
        assert_eq!(short_token("Gamepad:A"), "A");
    }

    #[test]
    fn compute_timing_percentiles_handles_empty_and_outliers() {
        assert_eq!(compute_timing_percentiles(&[]), (0.0, 0.0, 0.0, 0.0, 0.0));
        let mut samples = vec![4167u32; 95];
        samples.extend([5000, 5200, 8400, 9000, 12500]);
        let (p50, p95, p99, max, gt8) = compute_timing_percentiles(&samples);
        assert!((p50 - 4.167).abs() < 0.01);
        assert!((p95 - 4.167).abs() < 0.01);
        assert!((p99 - 9.0).abs() < 0.01);
        assert!((max - 12.5).abs() < 0.01);
        assert!((gt8 - 3.0).abs() < 0.01);
    }

    #[test]
    fn select_hud_fps_prefers_guest_rate_unless_eco_active() {
        assert_eq!(select_hud_fps(false, Some(620.0), 240.0, 240.0), 620.0);
        assert_eq!(select_hud_fps(true, Some(60.0), 15.0, 15.0), 15.0);
        assert_eq!(select_hud_fps(false, Some(0.0), 0.0, 0.0), 0.0);
        assert_eq!(select_hud_fps(false, None, 144.0, 120.0), 144.0);
        assert_eq!(select_hud_fps(false, None, 0.0, 88.0), 88.0);
    }
}
