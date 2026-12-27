//! Daemonless P2P D-Bus `org.qemu.Display1` client with zero-copy DMABUF scanout,
//! software scanout fallback, `NO_REPLY_EXPECTED` MultiTouch/Keyboard input, and clipboard helpers.

use std::os::fd::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const MAX_DMABUF_PLANES: usize = 4;

use gio::prelude::*;
use gio::{
    Cancellable, DBusCallFlags, DBusConnection, DBusConnectionFlags, DBusMessage,
    DBusMessageFlags, DBusNodeInfo, DBusSendMessageFlags, UnixFDList,
};
use glib::variant::Handle;
use parking_lot::Mutex;
use qp_input::qkey::canonical_name_to_qnum;
use qp_input::sink::{GuestInputEvent, InputSink, TouchKind};
use qp_input::InputError;

use crate::lifecycle::GuestCommandSender;
use crate::qmp::QmpClient;
use crate::{QemuError, QemuResult};

pub const FOURCC_AB24: u32 = 0x3432_4241; // 'AB24'
pub const FOURCC_XB24: u32 = 0x3432_4258; // 'XB24'
pub const FOURCC_AR24: u32 = 0x3432_5241; // 'AR24'
pub const FOURCC_XR24: u32 = 0x3432_5258; // 'XR24'

const CONSOLE_OBJECT_PATH: &str = "/org/qemu/Display1/Console_0";
const CLIPBOARD_OBJECT_PATH: &str = "/org/qemu/Display1/Clipboard";
const LISTENER_OBJECT_PATH: &str = "/org/qemu/Display1/Listener";

const IFACE_CONSOLE: &str = "org.qemu.Display1.Console";
const IFACE_MULTITOUCH: &str = "org.qemu.Display1.MultiTouch";
const IFACE_KEYBOARD: &str = "org.qemu.Display1.Keyboard";
const IFACE_CLIPBOARD: &str = "org.qemu.Display1.Clipboard";
const IFACE_LISTENER: &str = "org.qemu.Display1.Listener";
const IFACE_LISTENER_DMABUF2: &str = "org.qemu.Display1.Listener.Unix.ScanoutDMABUF2";
const IFACE_PROPERTIES: &str = "org.freedesktop.DBus.Properties";
const IFACE_INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

const DEFAULT_MAX_SLOTS: i32 = 10;
const DBUS_CALL_TIMEOUT_MS: i32 = 5_000;
const MAX_BATCH_TOUCH_EVENTS: usize = 32;

const FPS_BUCKET_MS: u64 = 5;
const FPS_BUCKET_NS: u64 = FPS_BUCKET_MS * 1_000_000;
const FPS_NUM_BUCKETS: usize = 200; // 200 * 5 ms = 1000 ms exact rolling window
const FPS_COUNT_MASK: u64 = 0x00ff_ffff;
const FPS_SLOT_SHIFT: u32 = 24;

const LISTENER_XML: &str = r#"
<node>
  <interface name="org.qemu.Display1.Listener">
    <method name="Scanout">
      <arg type="u" name="width" direction="in"/>
      <arg type="u" name="height" direction="in"/>
      <arg type="u" name="stride" direction="in"/>
      <arg type="u" name="pixman_format" direction="in"/>
      <arg type="ay" name="data" direction="in"/>
    </method>
    <method name="Update">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
      <arg type="i" name="width" direction="in"/>
      <arg type="i" name="height" direction="in"/>
      <arg type="u" name="stride" direction="in"/>
      <arg type="u" name="pixman_format" direction="in"/>
      <arg type="ay" name="data" direction="in"/>
    </method>
    <method name="ScanoutDMABUF">
      <arg type="h" name="dmabuf" direction="in"/>
      <arg type="u" name="width" direction="in"/>
      <arg type="u" name="height" direction="in"/>
      <arg type="u" name="stride" direction="in"/>
      <arg type="u" name="fourcc" direction="in"/>
      <arg type="t" name="modifier" direction="in"/>
      <arg type="b" name="y0_top" direction="in"/>
    </method>
    <method name="UpdateDMABUF">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
      <arg type="i" name="width" direction="in"/>
      <arg type="i" name="height" direction="in"/>
    </method>
    <method name="Disable"/>
    <method name="MouseSet">
      <arg type="i" name="x" direction="in"/>
      <arg type="i" name="y" direction="in"/>
      <arg type="i" name="on" direction="in"/>
    </method>
    <method name="CursorDefine">
      <arg type="i" name="width" direction="in"/>
      <arg type="i" name="height" direction="in"/>
      <arg type="i" name="hot_x" direction="in"/>
      <arg type="i" name="hot_y" direction="in"/>
      <arg type="ay" name="data" direction="in"/>
    </method>
    <property type="as" name="Interfaces" access="read"/>
  </interface>
  <interface name="org.qemu.Display1.Listener.Unix.ScanoutDMABUF2">
    <method name="ScanoutDMABUF2">
      <arg type="ah" name="dmabuf" direction="in"/>
      <arg type="u" name="x" direction="in"/>
      <arg type="u" name="y" direction="in"/>
      <arg type="u" name="width" direction="in"/>
      <arg type="u" name="height" direction="in"/>
      <arg type="au" name="offset" direction="in"/>
      <arg type="au" name="stride" direction="in"/>
      <arg type="u" name="num_planes" direction="in"/>
      <arg type="u" name="fourcc" direction="in"/>
      <arg type="u" name="backing_width" direction="in"/>
      <arg type="u" name="backing_height" direction="in"/>
      <arg type="t" name="modifier" direction="in"/>
      <arg type="b" name="y0_top" direction="in"/>
    </method>
  </interface>
</node>
"#;

/// Sanitized zero-copy DMABUF frame ready for `gdk4::DmabufTextureBuilder`.
/// Stores up to `MAX_DMABUF_PLANES` inline to avoid heap allocations on every scanout frame.
#[derive(Debug)]
pub struct DmabufFrame {
    pub fds: [Option<OwnedFd>; MAX_DMABUF_PLANES],
    pub fd_count: u8,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub backing_width: u32,
    pub backing_height: u32,
    pub offsets: [u32; MAX_DMABUF_PLANES],
    pub strides: [u32; MAX_DMABUF_PLANES],
    pub num_planes: u32,
    /// Opaque-safe DRM fourcc (`AB24 -> XB24`, `AR24 -> XR24`).
    pub fourcc: u32,
    /// Unmodified fourcc emitted by QEMU before sanitization.
    pub original_fourcc: u32,
    pub modifier: u64,
    pub y0_top: bool,
}

/// Frame stream delivered from the P2P D-Bus listener to the GTK4 viewport.
#[derive(Debug)]
pub enum FrameEvent {
    Dmabuf(DmabufFrame),
    DmabufUpdate,
    SwScanout {
        width: u32,
        height: u32,
        stride: u32,
        rgba: Arc<[u8]>,
    },
    Disabled,
}

/// Snapshot of atomic display frame counters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameStatsSnapshot {
    pub frame_count: u64,
    pub fps_1s: f64,
    pub console_width: u32,
    pub console_height: u32,
}

#[derive(Default)]
struct FrameMailboxInner {
    latest_frame: Option<FrameEvent>,
    dmabuf_update: bool,
    disabled: bool,
    pending_paired_updates: u8,
    last_paired_at: Option<Instant>,
}

type FrameWaker = Arc<dyn Fn() + Send + Sync>;

struct FrameMailboxState {
    inner: Mutex<FrameMailboxInner>,
    dropped_frames: AtomicU64,
    pending: AtomicBool,
    wake_armed: AtomicBool,
    waker: Mutex<Option<FrameWaker>>,
}

impl Default for FrameMailboxState {
    fn default() -> Self {
        Self {
            inner: Mutex::new(FrameMailboxInner::default()),
            dropped_frames: AtomicU64::new(0),
            pending: AtomicBool::new(false),
            wake_armed: AtomicBool::new(false),
            waker: Mutex::new(None),
        }
    }
}

/// Depth-1 latest-frame mailbox so the UI always presents the newest guest frame with zero
/// queued latency and immediately closes any superseded `OwnedFd`.
/// Supports a coalesced idle->active waker so the UI sleeps at 0 Hz while idle.
#[derive(Clone, Default)]
pub struct FrameMailbox {
    state: Arc<FrameMailboxState>,
}

pub struct DrainedFrames {
    pub latest_frame: Option<FrameEvent>,
    pub dmabuf_update: bool,
    pub disabled: bool,
}

impl FrameMailbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_waker(&self, waker: Option<FrameWaker>) {
        *self.state.waker.lock() = waker;
        self.state.wake_armed.store(false, Ordering::Release);
    }

    /// Arms the idle waker. Returns `false` if a frame raced in and the consumer must stay active.
    pub fn arm_waker(&self) -> bool {
        // SeqCst pair prevents lost wakeups between arm_waker() and notify_if_armed().
        self.state.wake_armed.store(true, Ordering::SeqCst);
        if self.state.pending.load(Ordering::SeqCst) {
            self.state.wake_armed.store(false, Ordering::Release);
            return false;
        }
        true
    }

    pub fn has_pending(&self) -> bool {
        self.state.pending.load(Ordering::Acquire)
    }

    pub fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    fn notify_if_armed(&self) {
        self.state.pending.store(true, Ordering::SeqCst);
        if self.state.wake_armed.load(Ordering::SeqCst)
            && self.state.wake_armed.swap(false, Ordering::AcqRel)
        {
            let waker = self.state.waker.lock().clone();
            if let Some(cb) = waker {
                cb();
            }
        }
    }

    pub fn push(&self, event: FrameEvent) {
        {
            let mut inner = self.state.inner.lock();
            match event {
                FrameEvent::Dmabuf(_) => {
                    // Dropping any superseded frame immediately closes its OwnedFd.
                    if inner.latest_frame.replace(event).is_some() {
                        self.state.dropped_frames.fetch_add(1, Ordering::Relaxed);
                    }
                    inner.dmabuf_update = false;
                    inner.disabled = false;
                    let now = Instant::now();
                    if inner
                        .last_paired_at
                        .is_some_and(|t| now.duration_since(t) > Duration::from_millis(8))
                    {
                        inner.pending_paired_updates = 0;
                    }
                    // Clamp to 1 so rapid back-to-back scanouts never swallow a standalone UpdateDMABUF.
                    inner.pending_paired_updates = 1;
                    inner.last_paired_at = Some(now);
                }
                FrameEvent::SwScanout { .. } => {
                    inner.latest_frame = Some(event);
                    inner.dmabuf_update = false;
                    inner.disabled = false;
                    inner.pending_paired_updates = 0;
                    inner.last_paired_at = None;
                }
                FrameEvent::DmabufUpdate => {
                    inner.dmabuf_update = true;
                }
                FrameEvent::Disabled => {
                    inner.disabled = true;
                }
            }
        }
        self.notify_if_armed();
    }

    /// Consumes a 1:1 paired `UpdateDMABUF` marker emitted right after `ScanoutDMABUF`/`ScanoutDMABUF2`.
    /// Returns `true` when this update belongs to a recently received scanout frame.
    pub fn consume_paired_update(&self, max_age: Duration) -> bool {
        let mut inner = self.state.inner.lock();
        if inner.pending_paired_updates == 0 {
            return false;
        }
        let fresh = inner.last_paired_at.is_some_and(|ts| ts.elapsed() <= max_age);
        if !fresh {
            inner.pending_paired_updates = 0;
            inner.last_paired_at = None;
            return false;
        }
        inner.pending_paired_updates -= 1;
        if inner.pending_paired_updates == 0 {
            inner.last_paired_at = None;
        }
        true
    }

    pub fn take(&self) -> DrainedFrames {
        let mut inner = self.state.inner.lock();
        let latest_frame = inner.latest_frame.take();
        let dmabuf_update = inner.dmabuf_update;
        let disabled = inner.disabled;
        inner.dmabuf_update = false;
        inner.disabled = false;
        self.state.pending.store(false, Ordering::Release);
        DrainedFrames {
            latest_frame,
            dmabuf_update,
            disabled,
        }
    }

    pub fn dropped_count(&self) -> u64 {
        self.state.dropped_frames.load(Ordering::Relaxed)
    }
}

pub struct FrameMetrics {
    epoch: Instant,
    last_frame_ns: AtomicU64,
    frame_count: AtomicU64,
    scanout_count: AtomicU64,
    update_count: AtomicU64,
    console_size: AtomicU64,
    /// Lock-free 1-second rolling ring buffer; each bucket packs `(slot_id << 24) | count`.
    buckets: [AtomicU64; FPS_NUM_BUCKETS],
}

impl FrameMetrics {
    fn new() -> Self {
        Self {
            epoch: Instant::now(),
            last_frame_ns: AtomicU64::new(0),
            frame_count: AtomicU64::new(0),
            scanout_count: AtomicU64::new(0),
            update_count: AtomicU64::new(0),
            console_size: AtomicU64::new(0),
            buckets: std::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    fn fps_1s_at_ns(&self, now_ns: u64) -> f64 {
        let last = self.last_frame_ns.load(Ordering::Relaxed);
        if last == 0 {
            return 0.0;
        }
        if now_ns.saturating_sub(last) > 1_200_000_000 {
            return 0.0;
        }
        let now_slot = (now_ns / FPS_BUCKET_NS) + 1;
        let mut total = 0u64;
        for bucket in &self.buckets {
            let val = bucket.load(Ordering::Relaxed);
            let slot = val >> FPS_SLOT_SHIFT;
            if slot != 0 && slot <= now_slot && now_slot - slot < FPS_NUM_BUCKETS as u64 {
                total += val & FPS_COUNT_MASK;
            }
        }
        total as f64
    }

    /// Lock-free rolling 1-second FPS estimate; decays to `0.0` once idle for >1.2 s.
    pub fn fps_1s_fast(&self) -> f64 {
        self.fps_1s_at_ns(self.epoch.elapsed().as_nanos() as u64)
    }

    /// Rolling 1-second guest scanout FPS with immediate expiry of stale timestamps.
    pub fn fps_1s_live(&self) -> f64 {
        self.fps_1s_at_ns(self.epoch.elapsed().as_nanos() as u64)
    }

    pub fn event_counts(&self) -> (u64, u64) {
        (
            self.scanout_count.load(Ordering::Relaxed),
            self.update_count.load(Ordering::Relaxed),
        )
    }

    fn record_scanout(&self) {
        self.scanout_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_update(&self) {
        self.update_count.fetch_add(1, Ordering::Relaxed);
    }

    fn record_frame_at_ns(&self, width: u32, height: u32, mono_ns: u64) {
        self.frame_count.fetch_add(1, Ordering::Relaxed);
        let packed = ((width as u64) << 32) | (height as u64);
        self.console_size.store(packed, Ordering::Relaxed);
        self.last_frame_ns.store(mono_ns.max(1), Ordering::Relaxed);

        let slot = (mono_ns / FPS_BUCKET_NS) + 1;
        let idx = (slot as usize) % FPS_NUM_BUCKETS;
        let bucket = &self.buckets[idx];
        let mut cur = bucket.load(Ordering::Relaxed);
        loop {
            let cur_slot = cur >> FPS_SLOT_SHIFT;
            let cur_cnt = cur & FPS_COUNT_MASK;
            let next = if cur_slot == slot {
                (slot << FPS_SLOT_SHIFT) | cur_cnt.saturating_add(1).min(FPS_COUNT_MASK)
            } else if cur_slot < slot {
                (slot << FPS_SLOT_SHIFT) | 1
            } else {
                break;
            };
            match bucket.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    fn record_frame(&self, width: u32, height: u32) {
        let mono_ns = self.epoch.elapsed().as_nanos() as u64;
        self.record_frame_at_ns(width, height, mono_ns);
    }

    fn snapshot(&self) -> FrameStatsSnapshot {
        let fps = self.fps_1s_live();
        let packed = self.console_size.load(Ordering::Relaxed);
        FrameStatsSnapshot {
            frame_count: self.frame_count.load(Ordering::Relaxed),
            fps_1s: fps,
            console_width: (packed >> 32) as u32,
            console_height: (packed & 0xffff_ffff) as u32,
        }
    }
}

/// Rewrites alpha fourccs (`AB24`, `AR24`) to opaque variants (`XB24`, `XR24`) so opaque guest
/// framebuffers with `alpha=0` remain visible under `gdk4::DmabufTextureBuilder`.
pub const fn sanitize_fourcc(fourcc: u32) -> u32 {
    match fourcc {
        FOURCC_AB24 => FOURCC_XB24,
        FOURCC_AR24 => FOURCC_XR24,
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn sanitize_dmabuf_frame_inline(
    fds: [Option<OwnedFd>; MAX_DMABUF_PLANES],
    fd_count: usize,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    offsets: [u32; MAX_DMABUF_PLANES],
    offset_count: usize,
    strides: [u32; MAX_DMABUF_PLANES],
    stride_count: usize,
    num_planes: u32,
    fourcc: u32,
    backing_width: u32,
    backing_height: u32,
    modifier: u64,
    y0_top: bool,
) -> Option<DmabufFrame> {
    let n = num_planes as usize;
    if fd_count == 0
        || n == 0
        || n > MAX_DMABUF_PLANES
        || fd_count < n
        || width == 0
        || height == 0
        || stride_count < n
        || offset_count < n
        || strides[0] == 0
    {
        return None;
    }

    let sanitized_fourcc = sanitize_fourcc(fourcc);
    Some(DmabufFrame {
        fds,
        fd_count: fd_count.min(MAX_DMABUF_PLANES) as u8,
        x,
        y,
        width,
        height,
        backing_width: if backing_width == 0 {
            width
        } else {
            backing_width
        },
        backing_height: if backing_height == 0 {
            height
        } else {
            backing_height
        },
        offsets,
        strides,
        num_planes,
        fourcc: sanitized_fourcc,
        original_fourcc: fourcc,
        modifier,
        y0_top,
    })
}

/// Validates and sanitizes an incoming DMABUF scanout frame.
///
/// Drops transient empty frames (`strides[0] == 0`, zero dimensions, missing planes, or empty FDs)
/// that QEMU emits across 3D mode switches so the viewer keeps its previous valid texture.
#[allow(clippy::too_many_arguments)]
pub fn sanitize_dmabuf_frame(
    fds: Vec<OwnedFd>,
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    offsets: Vec<u32>,
    strides: Vec<u32>,
    num_planes: u32,
    fourcc: u32,
    backing_width: u32,
    backing_height: u32,
    modifier: u64,
    y0_top: bool,
) -> Option<DmabufFrame> {
    let mut fd_arr: [Option<OwnedFd>; MAX_DMABUF_PLANES] = [None, None, None, None];
    let mut fd_count = 0usize;
    for fd in fds.into_iter().take(MAX_DMABUF_PLANES) {
        fd_arr[fd_count] = Some(fd);
        fd_count += 1;
    }
    let mut off_arr = [0u32; MAX_DMABUF_PLANES];
    let off_count = offsets.len().min(MAX_DMABUF_PLANES);
    off_arr[..off_count].copy_from_slice(&offsets[..off_count]);
    let mut str_arr = [0u32; MAX_DMABUF_PLANES];
    let str_count = strides.len().min(MAX_DMABUF_PLANES);
    str_arr[..str_count].copy_from_slice(&strides[..str_count]);

    sanitize_dmabuf_frame_inline(
        fd_arr,
        fd_count,
        x,
        y,
        width,
        height,
        off_arr,
        off_count,
        str_arr,
        str_count,
        num_planes,
        fourcc,
        backing_width,
        backing_height,
        modifier,
        y0_top,
    )
}

fn encode_send_events_body(events: &[(u32, u64, f64, f64)]) -> glib::Variant {
    (events,).to_variant()
}

/// Lock-free `NO_REPLY_EXPECTED` P2P D-Bus input and console control handle.
pub struct QemuInputSender {
    conn: DBusConnection,
    max_slots: i32,
    supports_batch_touch: bool,
    in_batch: bool,
    touch_batch: Vec<(u32, u64, f64, f64)>,
    guest_cmd: Option<GuestCommandSender>,
}

impl Clone for QemuInputSender {
    fn clone(&self) -> Self {
        Self {
            conn: self.conn.clone(),
            max_slots: self.max_slots,
            supports_batch_touch: self.supports_batch_touch,
            in_batch: false,
            touch_batch: Vec::new(),
            guest_cmd: self.guest_cmd.clone(),
        }
    }
}

impl QemuInputSender {
    /// Attaches the guest `ctrl.sock` command transport so Unicode `GuestInputEvent::Text`
    /// events commit directly through the in-guest `QemuPlayIME`.
    pub fn with_guest_cmd(mut self, cmd: GuestCommandSender) -> Self {
        self.guest_cmd = Some(cmd);
        self
    }

    /// Returns `true` when QEMU exposes `org.qemu.Display1.MultiTouch.SendEvents(a(utdd))`.
    pub fn supports_batch_touch(&self) -> bool {
        self.supports_batch_touch
    }

    fn send_touch_raw(&self, kind: u32, slot: u64, x_px: f64, y_px: f64) -> QemuResult<()> {
        let msg = DBusMessage::new_method_call(
            None,
            CONSOLE_OBJECT_PATH,
            Some(IFACE_MULTITOUCH),
            "SendEvent",
        );
        msg.set_flags(DBusMessageFlags::NO_REPLY_EXPECTED);
        msg.set_body(&(kind, slot, x_px, y_px).to_variant());
        self.conn.send_message(&msg, DBusSendMessageFlags::NONE)?;
        Ok(())
    }

    fn send_touch_batch_raw(&self, events: &[(u32, u64, f64, f64)]) -> QemuResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        if !self.supports_batch_touch || events.len() == 1 {
            for &(kind, slot, x_px, y_px) in events {
                self.send_touch_raw(kind, slot, x_px, y_px)?;
            }
            return Ok(());
        }
        let msg = DBusMessage::new_method_call(
            None,
            CONSOLE_OBJECT_PATH,
            Some(IFACE_MULTITOUCH),
            "SendEvents",
        );
        msg.set_flags(DBusMessageFlags::NO_REPLY_EXPECTED);
        msg.set_body(&encode_send_events_body(events));
        self.conn.send_message(&msg, DBusSendMessageFlags::NONE)?;
        Ok(())
    }

    /// Sends a multi-touch event using **guest pixel coordinates** `(x_px, y_px)` with
    /// `NO_REPLY_EXPECTED` (~18 us host send latency).
    pub fn send_touch_event(
        &self,
        kind: TouchKind,
        slot: u64,
        x_px: f64,
        y_px: f64,
    ) -> QemuResult<()> {
        if !x_px.is_finite() || !y_px.is_finite() {
            return Err(QemuError::InvalidConfig(format!(
                "non-finite touch coordinate ({x_px}, {y_px})"
            )));
        }
        self.send_touch_raw(kind as u32, slot, x_px, y_px)
    }

    /// Sends multiple multi-touch events in one `NO_REPLY_EXPECTED` `SendEvents` call when QEMU
    /// supports batched touch, falling back transparently to individual `SendEvent` calls.
    pub fn send_touch_events(&self, events: &[(TouchKind, u64, f64, f64)]) -> QemuResult<()> {
        if events.is_empty() {
            return Ok(());
        }
        for &(_, _, x_px, y_px) in events {
            if !x_px.is_finite() || !y_px.is_finite() {
                return Err(QemuError::InvalidConfig(format!(
                    "non-finite touch coordinate ({x_px}, {y_px})"
                )));
            }
        }
        if !self.supports_batch_touch || events.len() == 1 {
            for &(kind, slot, x_px, y_px) in events {
                self.send_touch_raw(kind as u32, slot, x_px, y_px)?;
            }
            return Ok(());
        }
        let raw: Vec<(u32, u64, f64, f64)> = events
            .iter()
            .map(|&(k, s, x, y)| (k as u32, s, x, y))
            .collect();
        self.send_touch_batch_raw(&raw)
    }

    fn flush_touch_batch(&mut self) -> QemuResult<()> {
        if self.touch_batch.is_empty() {
            return Ok(());
        }
        let res = self.send_touch_batch_raw(&self.touch_batch);
        self.touch_batch.clear();
        res
    }

    /// Sends a QEMU QNumber key press or release with `NO_REPLY_EXPECTED`.
    pub fn send_key(&self, qcode: u32, down: bool) -> QemuResult<()> {
        let method = if down { "Press" } else { "Release" };
        let msg = DBusMessage::new_method_call(
            None,
            CONSOLE_OBJECT_PATH,
            Some(IFACE_KEYBOARD),
            method,
        );
        msg.set_flags(DBusMessageFlags::NO_REPLY_EXPECTED);
        msg.set_body(&(qcode,).to_variant());
        self.conn.send_message(&msg, DBusSendMessageFlags::NONE)?;
        Ok(())
    }

    /// Synchronously flushes queued fire-and-forget D-Bus messages to QEMU.
    pub fn flush_sync(&self) -> QemuResult<()> {
        self.conn.flush_sync(None::<&Cancellable>)?;
        Ok(())
    }

    /// Returns QEMU's reported `org.qemu.Display1.MultiTouch.MaxSlots` (defaults to `10`).
    pub fn max_slots(&self) -> i32 {
        self.max_slots
    }

    /// Notifies QEMU of the host viewport physical and pixel geometry (`Console.SetUIInfo`).
    pub fn set_ui_info(
        &self,
        width_mm: u16,
        height_mm: u16,
        xoff: i32,
        yoff: i32,
        width: u32,
        height: u32,
    ) -> QemuResult<()> {
        self.conn.call_sync(
            None,
            CONSOLE_OBJECT_PATH,
            IFACE_CONSOLE,
            "SetUIInfo",
            Some(&(width_mm, height_mm, xoff, yoff, width, height).to_variant()),
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        Ok(())
    }

    /// Registers this client on QEMU's `/org/qemu/Display1/Clipboard` interface.
    pub fn clipboard_register(&self) -> QemuResult<()> {
        self.conn.call_sync(
            None,
            CLIPBOARD_OBJECT_PATH,
            IFACE_CLIPBOARD,
            "Register",
            None,
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        Ok(())
    }

    /// Unregisters this client from `/org/qemu/Display1/Clipboard`.
    pub fn clipboard_unregister(&self) -> QemuResult<()> {
        self.conn.call_sync(
            None,
            CLIPBOARD_OBJECT_PATH,
            IFACE_CLIPBOARD,
            "Unregister",
            None,
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        Ok(())
    }

    /// Advertises clipboard ownership and MIME types to QEMU.
    pub fn clipboard_grab(&self, selection: u32, serial: u32, mimes: &[&str]) -> QemuResult<()> {
        let mime_vec: Vec<String> = mimes.iter().map(|s| (*s).to_string()).collect();
        self.conn.call_sync(
            None,
            CLIPBOARD_OBJECT_PATH,
            IFACE_CLIPBOARD,
            "Grab",
            Some(&(selection, serial, mime_vec).to_variant()),
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        Ok(())
    }

    /// Releases clipboard ownership on the guest selection.
    pub fn clipboard_release(&self, selection: u32) -> QemuResult<()> {
        self.conn.call_sync(
            None,
            CLIPBOARD_OBJECT_PATH,
            IFACE_CLIPBOARD,
            "Release",
            Some(&(selection,).to_variant()),
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        Ok(())
    }

    /// Requests clipboard contents from QEMU for `mimes`, returning `(reply_mime, payload)`.
    pub fn clipboard_request(
        &self,
        selection: u32,
        mimes: &[&str],
    ) -> QemuResult<(String, Vec<u8>)> {
        let mime_vec: Vec<String> = mimes.iter().map(|s| (*s).to_string()).collect();
        let reply = self.conn.call_sync(
            None,
            CLIPBOARD_OBJECT_PATH,
            IFACE_CLIPBOARD,
            "Request",
            Some(&(selection, mime_vec).to_variant()),
            None,
            DBusCallFlags::NONE,
            DBUS_CALL_TIMEOUT_MS,
            None::<&Cancellable>,
        )?;
        let mime = reply
            .child_value(0)
            .get::<String>()
            .ok_or_else(|| QemuError::Dbus("Clipboard.Request missing reply_mime".to_string()))?;
        let data = reply
            .child_value(1)
            .get::<Vec<u8>>()
            .ok_or_else(|| QemuError::Dbus("Clipboard.Request missing data bytes".to_string()))?;
        Ok((mime, data))
    }

    fn tap_key_name(&self, name: &str) -> QemuResult<()> {
        if let Some(qcode) = canonical_name_to_qnum(name) {
            self.send_key(qcode, true)?;
            self.send_key(qcode, false)?;
        }
        Ok(())
    }
}

impl InputSink for QemuInputSender {
    fn begin_batch(&mut self) {
        self.in_batch = true;
    }

    fn end_batch(&mut self) -> Result<(), InputError> {
        self.in_batch = false;
        self.flush_touch_batch()
            .map_err(|err| InputError::Sink(err.to_string()))
    }

    fn send(&mut self, event: GuestInputEvent) -> Result<(), InputError> {
        if let GuestInputEvent::Touch {
            kind,
            slot,
            x_px,
            y_px,
        } = event
        {
            if self.in_batch && self.supports_batch_touch {
                if !x_px.is_finite() || !y_px.is_finite() {
                    return Err(InputError::Sink(format!(
                        "non-finite touch coordinate ({x_px}, {y_px})"
                    )));
                }
                self.touch_batch.push((kind as u32, slot, x_px, y_px));
                if self.touch_batch.len() >= MAX_BATCH_TOUCH_EVENTS {
                    self.flush_touch_batch()
                        .map_err(|err| InputError::Sink(err.to_string()))?;
                }
                return Ok(());
            }
            return self
                .send_touch_event(kind, slot, x_px, y_px)
                .map_err(|err| InputError::Sink(err.to_string()));
        }

        // Preserve strict causal ordering between buffered touches and keyboard/nav events.
        if !self.touch_batch.is_empty() {
            self.flush_touch_batch()
                .map_err(|err| InputError::Sink(err.to_string()))?;
        }

        let res = match event {
            GuestInputEvent::Touch { .. } => unreachable!(),
            GuestInputEvent::Key { qcode, down } => self.send_key(qcode, down),
            GuestInputEvent::NavBack => {
                if canonical_name_to_qnum("AcBack").is_some() {
                    self.tap_key_name("AcBack")
                } else {
                    self.tap_key_name("Escape")
                }
            }
            GuestInputEvent::NavHome => {
                if canonical_name_to_qnum("AcHome").is_some() {
                    self.tap_key_name("AcHome")
                } else {
                    self.tap_key_name("Home")
                }
            }
            GuestInputEvent::NavRecent => self.tap_key_name("AndroidRecent"),
            GuestInputEvent::Text(text) => {
                if let Some(ref cmd) = self.guest_cmd {
                    if let Err(err) = cmd.send_text(&text) {
                        tracing::debug!(?err, "guest IME text command failed");
                    }
                } else {
                    tracing::debug!("text injection skipped: no guest control channel attached");
                }
                Ok(())
            }
            GuestInputEvent::Tilt { .. } => {
                tracing::debug!("tilt event routed outside Display1 touch transport");
                Ok(())
            }
        };
        res.map_err(|err| InputError::Sink(err.to_string()))
    }

    fn flush(&mut self) -> Result<(), InputError> {
        self.flush_touch_batch()
            .and_then(|()| self.flush_sync())
            .map_err(|err| InputError::Sink(err.to_string()))
    }
}

/// Active daemonless P2P D-Bus session connected to QEMU `Console_0` and its Listener pump thread.
pub struct DbusDisplayClient {
    main_conn: DBusConnection,
    input: QemuInputSender,
    metrics: Arc<FrameMetrics>,
    cancellable: Cancellable,
    listener_loop: Option<glib::MainLoop>,
    listener_thread: Option<JoinHandle<()>>,
    stopped: Arc<AtomicBool>,
}

impl DbusDisplayClient {
    /// Opens the primary P2P D-Bus socket via QMP `getfd` + `add_client`, starts a dedicated
    /// Listener `glib::MainContext` thread (`AUTHENTICATION_CLIENT | DELAY_MESSAGE_PROCESSING`),
    /// and registers `/org/qemu/Display1/Listener` without deadlocking on `Listener.Interfaces`.
    pub fn connect(
        qmp: &mut QmpClient,
        mailbox: FrameMailbox,
        timeout: Duration,
        vcpu_count: usize,
    ) -> QemuResult<Self> {
        let (main_host_end, main_qemu_end) = UnixStream::pair().map_err(QemuError::io)?;
        let main_qemu_owned: OwnedFd = main_qemu_end.into();
        qmp.add_dbus_display_client(std::os::fd::AsFd::as_fd(&main_qemu_owned))?;
        drop(main_qemu_owned);

        let main_sock = socket_from_stream(main_host_end)?;
        let main_stream = main_sock.connection_factory_create_connection();
        let cancellable = Cancellable::new();
        let main_conn = DBusConnection::new_sync(
            &main_stream,
            None,
            DBusConnectionFlags::AUTHENTICATION_CLIENT,
            None,
            Some(&cancellable),
        )?;

        let (listener_host_end, listener_qemu_end) = UnixStream::pair().map_err(QemuError::io)?;
        let listener_qemu_fd: OwnedFd = listener_qemu_end.into();
        let metrics = Arc::new(FrameMetrics::new());
        let stopped = Arc::new(AtomicBool::new(false));
        let (ready_tx, ready_rx) =
            crossbeam_channel::bounded::<Result<glib::MainLoop, String>>(1);

        let metrics_thread = Arc::clone(&metrics);
        let cancel_thread = cancellable.clone();
        let stopped_thread = Arc::clone(&stopped);
        let listener_thread = std::thread::Builder::new()
            .name("qp-dbus-listener".to_string())
            .spawn(move || {
                crate::lifecycle::apply_host_thread_tuning(vcpu_count, false, true);
                run_listener_thread(
                    listener_host_end,
                    mailbox,
                    metrics_thread,
                    cancel_thread,
                    stopped_thread,
                    ready_tx,
                );
            })
            .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

        // Call RegisterListener on a helper thread so QEMU's server handshake unblocks the
        // listener thread concurrently while it pumps Listener.Interfaces queries.
        let reg_conn = main_conn.clone();
        let reg_cancel = cancellable.clone();
        let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as i32;
        let reg_handle = std::thread::Builder::new()
            .name("qp-dbus-register".to_string())
            .spawn(move || -> Result<(), String> {
                let fd_list = UnixFDList::new();
                let idx = fd_list
                    .append(listener_qemu_fd)
                    .map_err(|err| format!("failed to attach listener fd: {err}"))?;
                reg_conn
                    .call_with_unix_fd_list_sync(
                        None,
                        CONSOLE_OBJECT_PATH,
                        IFACE_CONSOLE,
                        "RegisterListener",
                        Some(&(Handle(idx),).to_variant()),
                        None,
                        DBusCallFlags::NONE,
                        timeout_ms,
                        Some(&fd_list),
                        Some(&reg_cancel),
                    )
                    .map_err(|err| format!("RegisterListener failed: {err}"))?;
                Ok(())
            })
            .map_err(|err| QemuError::SpawnFailed(err.to_string()))?;

        let listener_loop = match ready_rx.recv_timeout(timeout) {
            Ok(Ok(ml)) => ml,
            Ok(Err(err)) => {
                cancellable.cancel();
                let _ = reg_handle.join();
                let _ = listener_thread.join();
                return Err(QemuError::Dbus(err));
            }
            Err(_) => {
                cancellable.cancel();
                let _ = reg_handle.join();
                let _ = listener_thread.join();
                return Err(QemuError::DbusTimeout {
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
        };

        match reg_handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                stopped.store(true, Ordering::SeqCst);
                cancellable.cancel();
                listener_loop.quit();
                let _ = listener_thread.join();
                return Err(QemuError::Dbus(err));
            }
            Err(_) => {
                stopped.store(true, Ordering::SeqCst);
                cancellable.cancel();
                listener_loop.quit();
                let _ = listener_thread.join();
                return Err(QemuError::Dbus("RegisterListener thread panicked".to_string()));
            }
        }

        let max_slots = query_max_slots(&main_conn).unwrap_or_else(|err| {
            tracing::debug!(?err, "MultiTouch.MaxSlots query failed; using default {DEFAULT_MAX_SLOTS}");
            DEFAULT_MAX_SLOTS
        });
        let supports_batch_touch = probe_batch_multitouch(&main_conn);
        if supports_batch_touch {
            tracing::debug!("QEMU MultiTouch.SendEvents batched transport enabled");
        }

        let input = QemuInputSender {
            conn: main_conn.clone(),
            max_slots,
            supports_batch_touch,
            in_batch: false,
            touch_batch: Vec::with_capacity(MAX_BATCH_TOUCH_EVENTS),
            guest_cmd: None,
        };

        Ok(Self {
            main_conn,
            input,
            metrics,
            cancellable,
            listener_loop: Some(listener_loop),
            listener_thread: Some(listener_thread),
            stopped,
        })
    }

    pub fn input_sender(&self) -> QemuInputSender {
        self.input.clone()
    }

    pub fn max_slots(&self) -> i32 {
        self.input.max_slots()
    }

    pub fn stats(&self) -> FrameStatsSnapshot {
        self.metrics.snapshot()
    }

    pub fn metrics(&self) -> Arc<FrameMetrics> {
        Arc::clone(&self.metrics)
    }

    pub fn event_counts(&self) -> (u64, u64) {
        self.metrics.event_counts()
    }

    pub fn console_size(&self) -> (u32, u32) {
        let snap = self.metrics.snapshot();
        (snap.console_width, snap.console_height)
    }

    pub fn is_closed(&self) -> bool {
        self.main_conn.is_closed() || self.stopped.load(Ordering::Relaxed)
    }

    /// Stops the D-Bus listener loop, closes the P2P connection, and joins the pump thread.
    pub fn shutdown(&mut self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.cancellable.cancel();
        if let Some(ml) = self.listener_loop.take() {
            ml.quit();
        }
        if let Some(handle) = self.listener_thread.take() {
            if let Err(err) = handle.join() {
                tracing::warn!(?err, "D-Bus listener thread panicked during shutdown");
            }
        }
        if !self.main_conn.is_closed() {
            if let Err(err) = self.main_conn.close_sync(None::<&Cancellable>) {
                tracing::debug!(?err, "D-Bus main connection close returned error");
            }
        }
    }
}

impl Drop for DbusDisplayClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn socket_from_stream(stream: UnixStream) -> QemuResult<gio::Socket> {
    let raw = std::os::fd::IntoRawFd::into_raw_fd(stream);
    match unsafe { gio::Socket::from_fd(raw) } {
        Ok(sock) => Ok(sock),
        Err(err) => {
            // SAFETY: ownership was transferred to raw; reclaim and close it on error.
            unsafe {
                let _ = nix::libc::close(raw);
            }
            Err(err.into())
        }
    }
}

fn introspect_supports_batch_multitouch(xml: &str) -> bool {
    use glib::translate::ToGlibPtr;

    let Ok(node) = DBusNodeInfo::for_xml(xml) else {
        return false;
    };
    let Some(iface) = node.lookup_interface(IFACE_MULTITOUCH) else {
        return false;
    };
    let Some(method) = iface.lookup_method("SendEvents") else {
        return false;
    };
    let stash: glib::translate::Stash<'_, *mut gio::ffi::GDBusMethodInfo, _> = method.to_glib_none();
    // SAFETY: `stash.0` is a valid non-null `GDBusMethodInfo` owned by `method`, and GLib
    // guarantees `in_args` is either NULL or a NULL-terminated array of valid `GDBusArgInfo*`.
    unsafe {
        let in_args = (*stash.0).in_args;
        if in_args.is_null() {
            return false;
        }
        let first = *in_args;
        if first.is_null() || !(*in_args.add(1)).is_null() {
            return false;
        }
        let sig_ptr = (*first).signature;
        if sig_ptr.is_null() {
            return false;
        }
        std::ffi::CStr::from_ptr(sig_ptr).to_str().ok() == Some("a(utdd)")
    }
}

fn probe_batch_multitouch(conn: &DBusConnection) -> bool {
    let reply = match conn.call_sync(
        None,
        CONSOLE_OBJECT_PATH,
        IFACE_INTROSPECTABLE,
        "Introspect",
        None,
        None,
        DBusCallFlags::NONE,
        DBUS_CALL_TIMEOUT_MS,
        None::<&Cancellable>,
    ) {
        Ok(r) => r,
        Err(err) => {
            tracing::debug!(?err, "Console_0 Introspect failed; using SendEvent fallback");
            return false;
        }
    };
    reply
        .child_value(0)
        .get::<String>()
        .is_some_and(|xml| introspect_supports_batch_multitouch(&xml))
}

fn query_max_slots(conn: &DBusConnection) -> QemuResult<i32> {
    let reply = conn.call_sync(
        None,
        CONSOLE_OBJECT_PATH,
        IFACE_PROPERTIES,
        "Get",
        Some(&(IFACE_MULTITOUCH, "MaxSlots").to_variant()),
        None,
        DBusCallFlags::NONE,
        DBUS_CALL_TIMEOUT_MS,
        None::<&Cancellable>,
    )?;
    let inner = reply
        .child_value(0)
        .get::<glib::Variant>()
        .ok_or_else(|| QemuError::Dbus("MaxSlots response missing variant wrapper".to_string()))?;
    inner
        .get::<i32>()
        .ok_or_else(|| QemuError::Dbus("MaxSlots property was not an i32".to_string()))
}

fn run_listener_thread(
    listener_stream_end: UnixStream,
    mailbox: FrameMailbox,
    metrics: Arc<FrameMetrics>,
    cancellable: Cancellable,
    stopped: Arc<AtomicBool>,
    ready_tx: crossbeam_channel::Sender<Result<glib::MainLoop, String>>,
) {
    let context = glib::MainContext::new();
    let result = context.with_thread_default(|| {
        let sock = match socket_from_stream(listener_stream_end) {
            Ok(s) => s,
            Err(err) => {
                let _ = ready_tx.send(Err(err.to_string()));
                return;
            }
        };
        let io_stream = sock.connection_factory_create_connection();
        let conn = match DBusConnection::new_sync(
            &io_stream,
            None,
            DBusConnectionFlags::AUTHENTICATION_CLIENT
                | DBusConnectionFlags::DELAY_MESSAGE_PROCESSING,
            None,
            Some(&cancellable),
        ) {
            Ok(c) => c,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("listener auth failed: {err}")));
                return;
            }
        };

        let node_info = match DBusNodeInfo::for_xml(LISTENER_XML) {
            Ok(info) => info,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("listener XML parse failed: {err}")));
                return;
            }
        };

        let Some(listener_iface) = node_info.lookup_interface(IFACE_LISTENER) else {
            let _ = ready_tx.send(Err("missing org.qemu.Display1.Listener XML".to_string()));
            return;
        };
        let Some(dmabuf2_iface) = node_info.lookup_interface(IFACE_LISTENER_DMABUF2) else {
            let _ = ready_tx.send(Err("missing ScanoutDMABUF2 XML".to_string()));
            return;
        };

        let sw_fb = Arc::new(Mutex::new(SwFramebuffer::default()));

        let tx_v1 = mailbox.clone();
        let metrics_v1 = Arc::clone(&metrics);
        let sw_fb_v1 = Arc::clone(&sw_fb);
        let reg1 = conn
            .register_object(LISTENER_OBJECT_PATH, &listener_iface)
            .method_call(move |_, _, _, _, method, params, invocation| {
                handle_listener_v1_call(method, &params, &invocation, &tx_v1, &metrics_v1, &sw_fb_v1);
                invocation.return_value(None);
            })
            .property(|_, _, _, _, prop| {
                if prop == "Interfaces" {
                    vec![IFACE_LISTENER_DMABUF2].to_variant()
                } else {
                    Vec::<String>::new().to_variant()
                }
            })
            .build();

        let reg1 = match reg1 {
            Ok(id) => id,
            Err(err) => {
                let _ = ready_tx.send(Err(format!("register Listener failed: {err}")));
                return;
            }
        };

        let tx_v2 = mailbox;
        let metrics_v2 = Arc::clone(&metrics);
        let reg2 = conn
            .register_object(LISTENER_OBJECT_PATH, &dmabuf2_iface)
            .method_call(move |_, _, _, _, method, params, invocation| {
                if method == "ScanoutDMABUF2" {
                    handle_scanout_dmabuf2(&params, &invocation, &tx_v2, &metrics_v2);
                }
                invocation.return_value(None);
            })
            .build();

        let reg2 = match reg2 {
            Ok(id) => id,
            Err(err) => {
                let _ = conn.unregister_object(reg1);
                let _ = ready_tx.send(Err(format!("register ScanoutDMABUF2 failed: {err}")));
                return;
            }
        };

        let main_loop = glib::MainLoop::new(Some(&context), false);
        conn.start_message_processing();
        let _ = ready_tx.send(Ok(main_loop.clone()));
        if !stopped.load(Ordering::SeqCst) {
            main_loop.run();
        }

        let _ = conn.unregister_object(reg2);
        let _ = conn.unregister_object(reg1);
        let _ = conn.close_sync(None::<&Cancellable>);
    });

    if let Err(err) = result {
        tracing::error!(?err, "failed to acquire GLib MainContext on D-Bus listener thread");
    }
}

fn handle_listener_v1_call(
    method: &str,
    params: &glib::Variant,
    invocation: &gio::DBusMethodInvocation,
    mailbox: &FrameMailbox,
    metrics: &FrameMetrics,
    sw_fb: &Mutex<SwFramebuffer>,
) {
    match method {
        "ScanoutDMABUF" => {
            let msg = invocation.message();
            let fd_idx = params.child_value(0).get::<Handle>().map(|h| h.0).unwrap_or(-1);
            let width = params.child_value(1).get::<u32>().unwrap_or(0);
            let height = params.child_value(2).get::<u32>().unwrap_or(0);
            let stride = params.child_value(3).get::<u32>().unwrap_or(0);
            let fourcc = params.child_value(4).get::<u32>().unwrap_or(0);
            let modifier = params.child_value(5).get::<u64>().unwrap_or(0);
            let y0_top = params.child_value(6).get::<bool>().unwrap_or(false);

            let (fds, fd_count) = extract_fds_inline(msg.unix_fd_list().as_ref(), &[fd_idx]);
            if let Some(frame) = sanitize_dmabuf_frame_inline(
                fds,
                fd_count,
                0,
                0,
                width,
                height,
                [0; MAX_DMABUF_PLANES],
                1,
                [stride, 0, 0, 0],
                1,
                1,
                fourcc,
                width,
                height,
                modifier,
                y0_top,
            ) {
                metrics.record_scanout();
                metrics.record_frame(frame.width, frame.height);
                mailbox.push(FrameEvent::Dmabuf(frame));
            } else {
                tracing::debug!(width, height, stride, "ignoring transient empty ScanoutDMABUF");
            }
        }
        "Scanout" => {
            let width = params.child_value(0).get::<u32>().unwrap_or(0);
            let height = params.child_value(1).get::<u32>().unwrap_or(0);
            let stride = params.child_value(2).get::<u32>().unwrap_or(0);
            let pixman_fmt = params.child_value(3).get::<u32>().unwrap_or(0);
            let data = params
                .child_value(4)
                .get::<Vec<u8>>()
                .unwrap_or_default();

            let mut fb = sw_fb.lock();
            if fb.apply_scanout(width, height, stride, pixman_fmt, &data) {
                let out_stride = fb.width * 4;
                metrics.record_scanout();
                metrics.record_frame(fb.width, fb.height);
                mailbox.push(FrameEvent::SwScanout {
                    width: fb.width,
                    height: fb.height,
                    stride: out_stride,
                    rgba: Arc::from(fb.rgba.as_slice()),
                });
            }
        }
        "Update" => {
            let x = params.child_value(0).get::<i32>().unwrap_or(0);
            let y = params.child_value(1).get::<i32>().unwrap_or(0);
            let width = params.child_value(2).get::<i32>().unwrap_or(0);
            let height = params.child_value(3).get::<i32>().unwrap_or(0);
            let stride = params.child_value(4).get::<u32>().unwrap_or(0);
            let pixman_fmt = params.child_value(5).get::<u32>().unwrap_or(0);
            let data = params
                .child_value(6)
                .get::<Vec<u8>>()
                .unwrap_or_default();

            let mut fb = sw_fb.lock();
            if fb.apply_update(x, y, width, height, stride, pixman_fmt, &data) {
                let out_stride = fb.width * 4;
                metrics.record_update();
                metrics.record_frame(fb.width, fb.height);
                mailbox.push(FrameEvent::SwScanout {
                    width: fb.width,
                    height: fb.height,
                    stride: out_stride,
                    rgba: Arc::from(fb.rgba.as_slice()),
                });
            }
        }
        "UpdateDMABUF" => {
            let (w, h) = {
                let packed = metrics.console_size.load(Ordering::Relaxed);
                ((packed >> 32) as u32, (packed & 0xffff_ffff) as u32)
            };
            if w > 0 && h > 0 {
                metrics.record_update();
                // Stock VirGL emits ScanoutDMABUF2 and UpdateDMABUF back-to-back within ~50-200 us;
                // consume only that synchronous paired update so patched QEMU standalone in-place
                // UpdateDMABUF frames at 120-1000 Hz are never swallowed.
                if !mailbox.consume_paired_update(Duration::from_micros(600)) {
                    metrics.record_frame(w, h);
                    mailbox.push(FrameEvent::DmabufUpdate);
                }
            }
        }
        "Disable" => {
            mailbox.push(FrameEvent::Disabled);
        }
        "MouseSet" | "CursorDefine" => {}
        other => {
            tracing::debug!(method = other, "unhandled Listener v1 method");
        }
    }
}

fn handle_scanout_dmabuf2(
    params: &glib::Variant,
    invocation: &gio::DBusMethodInvocation,
    mailbox: &FrameMailbox,
    metrics: &FrameMetrics,
) {
    let msg = invocation.message();
    let handles_var = params.child_value(0);
    let mut fd_indices = [-1i32; MAX_DMABUF_PLANES];
    let n_handles = handles_var.n_children().min(MAX_DMABUF_PLANES);
    let mut idx_count = 0usize;
    for i in 0..n_handles {
        if let Some(h) = handles_var.child_value(i).get::<Handle>() {
            fd_indices[idx_count] = h.0;
            idx_count += 1;
        }
    }
    let (fds, fd_count) = extract_fds_inline(msg.unix_fd_list().as_ref(), &fd_indices[..idx_count]);

    let x = params.child_value(1).get::<u32>().unwrap_or(0);
    let y = params.child_value(2).get::<u32>().unwrap_or(0);
    let width = params.child_value(3).get::<u32>().unwrap_or(0);
    let height = params.child_value(4).get::<u32>().unwrap_or(0);
    let (offsets, offset_count) = extract_u32_array_inline(&params.child_value(5));
    let (strides, stride_count) = extract_u32_array_inline(&params.child_value(6));
    let num_planes = params.child_value(7).get::<u32>().unwrap_or(0);
    let fourcc = params.child_value(8).get::<u32>().unwrap_or(0);
    let backing_width = params.child_value(9).get::<u32>().unwrap_or(0);
    let backing_height = params.child_value(10).get::<u32>().unwrap_or(0);
    let modifier = params.child_value(11).get::<u64>().unwrap_or(0);
    let y0_top = params.child_value(12).get::<bool>().unwrap_or(false);

    if let Some(frame) = sanitize_dmabuf_frame_inline(
        fds,
        fd_count,
        x,
        y,
        width,
        height,
        offsets,
        offset_count,
        strides,
        stride_count,
        num_planes,
        fourcc,
        backing_width,
        backing_height,
        modifier,
        y0_top,
    ) {
        metrics.record_scanout();
        metrics.record_frame(frame.width, frame.height);
        mailbox.push(FrameEvent::Dmabuf(frame));
    } else {
        tracing::debug!(
            width,
            height,
            num_planes,
            "ignoring transient empty ScanoutDMABUF2 frame"
        );
    }
}

fn extract_u32_array_inline(var: &glib::Variant) -> ([u32; MAX_DMABUF_PLANES], usize) {
    let mut out = [0u32; MAX_DMABUF_PLANES];
    let n = var.n_children().min(MAX_DMABUF_PLANES);
    for (i, slot) in out.iter_mut().take(n).enumerate() {
        *slot = var.child_value(i).get::<u32>().unwrap_or(0);
    }
    (out, n)
}

fn extract_fds_inline(
    fd_list: Option<&UnixFDList>,
    indices: &[i32],
) -> ([Option<OwnedFd>; MAX_DMABUF_PLANES], usize) {
    let mut out: [Option<OwnedFd>; MAX_DMABUF_PLANES] = [None, None, None, None];
    let Some(list) = fd_list else {
        return (out, 0);
    };
    let mut count = 0usize;
    for &idx in indices.iter().take(MAX_DMABUF_PLANES) {
        if idx < 0 {
            continue;
        }
        match list.get(idx) {
            Ok(raw_fd) => {
                // `g_unix_fd_list_get` duplicates the FD; wrapping transfers sole ownership here.
                out[count] = Some(unsafe { OwnedFd::from_raw_fd(raw_fd) });
                count += 1;
            }
            Err(err) => {
                tracing::warn!(idx, ?err, "failed to extract DMABUF fd from UnixFDList");
            }
        }
    }
    (out, count)
}

/// Software framebuffer backing `Listener.Scanout` and partial `Listener.Update` calls.
#[derive(Default)]
struct SwFramebuffer {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl SwFramebuffer {
    fn apply_scanout(
        &mut self,
        width: u32,
        height: u32,
        stride: u32,
        pixman_fmt: u32,
        data: &[u8],
    ) -> bool {
        const MAX_SW_DIM: u32 = 8192;
        if width == 0 || height == 0 || stride == 0 || width > MAX_SW_DIM || height > MAX_SW_DIM {
            return false;
        }
        let Some(needed) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return false;
        };
        self.width = width;
        self.height = height;
        self.rgba.resize(needed, 0);
        blit_pixman_to_rgba(&mut self.rgba, self.width, 0, 0, width, height, stride, pixman_fmt, data)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_update(
        &mut self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        stride: u32,
        pixman_fmt: u32,
        data: &[u8],
    ) -> bool {
        if x < 0 || y < 0 || width <= 0 || height <= 0 || self.width == 0 || self.height == 0 {
            return false;
        }
        let x = x as u32;
        let y = y as u32;
        let w = (width as u32).min(self.width.saturating_sub(x));
        let h = (height as u32).min(self.height.saturating_sub(y));
        if w == 0 || h == 0 {
            return false;
        }
        blit_pixman_to_rgba(&mut self.rgba, self.width, x, y, w, h, stride, pixman_fmt, data)
    }
}

#[allow(clippy::too_many_arguments)]
fn blit_pixman_to_rgba(
    dst: &mut [u8],
    dst_width: u32,
    dst_x: u32,
    dst_y: u32,
    width: u32,
    height: u32,
    src_stride: u32,
    pixman_fmt: u32,
    src: &[u8],
) -> bool {
    const PIXMAN_A8R8G8B8: u32 = 0x2002_8888;
    const PIXMAN_X8R8G8B8: u32 = 0x2002_0888;
    const PIXMAN_A8B8G8R8: u32 = 0x2003_8888;
    const PIXMAN_X8B8G8R8: u32 = 0x2003_0888;
    const PIXMAN_B8G8R8A8: u32 = 0x2004_8888;
    const PIXMAN_B8G8R8X8: u32 = 0x2004_0888;
    const PIXMAN_R8G8B8A8: u32 = 0x2005_8888;
    const PIXMAN_R8G8B8X8: u32 = 0x2005_0888;
    const PIXMAN_R8G8B8: u32 = 0x1802_0888;
    const PIXMAN_B8G8R8: u32 = 0x1803_0888;
    const PIXMAN_R5G6B5: u32 = 0x1002_0565;

    let src_bpp = match pixman_fmt {
        PIXMAN_A8R8G8B8 | PIXMAN_X8R8G8B8 | PIXMAN_A8B8G8R8 | PIXMAN_X8B8G8R8 | PIXMAN_B8G8R8A8
        | PIXMAN_B8G8R8X8 | PIXMAN_R8G8B8A8 | PIXMAN_R8G8B8X8 => 4usize,
        PIXMAN_R8G8B8 | PIXMAN_B8G8R8 => 3usize,
        PIXMAN_R5G6B5 => 2usize,
        other => {
            tracing::debug!(format = format_args!("{other:#x}"), "unsupported pixman format");
            return false;
        }
    };

    let stride = src_stride as usize;
    let dst_stride = match (dst_width as usize).checked_mul(4) {
        Some(v) => v,
        None => return false,
    };
    let row_bytes = match (width as usize).checked_mul(4) {
        Some(v) => v,
        None => return false,
    };
    let src_row_bytes = match (width as usize).checked_mul(src_bpp) {
        Some(v) => v,
        None => return false,
    };
    macro_rules! blit_rows {
        ($pixel:expr) => {
            for row in 0..height as usize {
                let Some(src_row_start) = row.checked_mul(stride) else {
                    return false;
                };
                let Some(src_row_end) = src_row_start.checked_add(src_row_bytes) else {
                    return false;
                };
                if src_row_end > src.len() {
                    return false;
                }
                let src_row = &src[src_row_start..src_row_end];
                let Some(dy) = (dst_y as usize).checked_add(row) else {
                    return false;
                };
                let Some(dst_row_start) = dy
                    .checked_mul(dst_stride)
                    .and_then(|base| base.checked_add((dst_x as usize).saturating_mul(4)))
                else {
                    return false;
                };
                let Some(dst_row_end) = dst_row_start.checked_add(row_bytes) else {
                    return false;
                };
                if dst_row_end > dst.len() {
                    return false;
                }
                let dst_row = &mut dst[dst_row_start..dst_row_end];
                let f: fn(&[u8], &mut [u8]) = $pixel;
                for (s, d) in src_row.chunks_exact(src_bpp).zip(dst_row.chunks_exact_mut(4)) {
                    f(s, d);
                }
            }
        };
    }
    match pixman_fmt {
        PIXMAN_X8R8G8B8 => blit_rows!(|s, d| { d[0] = s[2]; d[1] = s[1]; d[2] = s[0]; d[3] = 255; }),
        PIXMAN_A8R8G8B8 => blit_rows!(|s, d| { d[0] = s[2]; d[1] = s[1]; d[2] = s[0]; d[3] = s[3]; }),
        PIXMAN_X8B8G8R8 => blit_rows!(|s, d| { d[0] = s[0]; d[1] = s[1]; d[2] = s[2]; d[3] = 255; }),
        PIXMAN_A8B8G8R8 => blit_rows!(|s, d| { d.copy_from_slice(s); }),
        PIXMAN_B8G8R8X8 => blit_rows!(|s, d| { d[0] = s[1]; d[1] = s[2]; d[2] = s[3]; d[3] = 255; }),
        PIXMAN_B8G8R8A8 => blit_rows!(|s, d| { d[0] = s[1]; d[1] = s[2]; d[2] = s[3]; d[3] = s[0]; }),
        PIXMAN_R8G8B8X8 => blit_rows!(|s, d| { d[0] = s[3]; d[1] = s[2]; d[2] = s[1]; d[3] = 255; }),
        PIXMAN_R8G8B8A8 => blit_rows!(|s, d| { d[0] = s[3]; d[1] = s[2]; d[2] = s[1]; d[3] = s[0]; }),
        PIXMAN_R8G8B8 => blit_rows!(|s, d| { d[0] = s[2]; d[1] = s[1]; d[2] = s[0]; d[3] = 255; }),
        PIXMAN_B8G8R8 => blit_rows!(|s, d| { d[0] = s[0]; d[1] = s[1]; d[2] = s[2]; d[3] = 255; }),
        PIXMAN_R5G6B5 => blit_rows!(|s, d| {
            let px = u16::from_le_bytes([s[0], s[1]]);
            let r = ((px >> 11) & 0x1f) as u8;
            let g = ((px >> 5) & 0x3f) as u8;
            let b = (px & 0x1f) as u8;
            d[0] = (r << 3) | (r >> 2);
            d[1] = (g << 2) | (g >> 4);
            d[2] = (b << 3) | (b >> 2);
            d[3] = 255;
        }),
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_fd() -> OwnedFd {
        std::fs::File::open("/dev/null")
            .expect("open /dev/null")
            .into()
    }

    #[test]
    fn dmabuf_sanitizer_rewrites_alpha_fourccs_and_preserves_y0_top() {
        assert_eq!(sanitize_fourcc(FOURCC_AB24), FOURCC_XB24);
        assert_eq!(sanitize_fourcc(FOURCC_AR24), FOURCC_XR24);
        assert_eq!(sanitize_fourcc(FOURCC_XB24), FOURCC_XB24);

        let ab = sanitize_dmabuf_frame(
            vec![dummy_fd()],
            0,
            0,
            1600,
            900,
            vec![0],
            vec![6400],
            1,
            FOURCC_AB24,
            1600,
            900,
            0x0300_0000_00e0_8014,
            true,
        )
        .expect("valid frame");
        assert_eq!(ab.fourcc, FOURCC_XB24);
        assert_eq!(ab.original_fourcc, FOURCC_AB24);
        assert!(ab.y0_top);

        let ar = sanitize_dmabuf_frame(
            vec![dummy_fd()],
            0,
            0,
            1280,
            720,
            vec![0],
            vec![5120],
            1,
            FOURCC_AR24,
            1280,
            720,
            0,
            false,
        )
        .expect("valid AR24 frame");
        assert_eq!(ar.fourcc, FOURCC_XR24);
        assert!(!ar.y0_top);
    }

    #[test]
    fn dmabuf_sanitizer_drops_transient_zero_stride_and_empty_fd_frames() {
        assert!(sanitize_dmabuf_frame(
            vec![dummy_fd()],
            0,
            0,
            1600,
            900,
            vec![0],
            vec![0],
            1,
            FOURCC_XB24,
            1600,
            900,
            0,
            false,
        )
        .is_none());

        assert!(sanitize_dmabuf_frame(
            Vec::new(),
            0,
            0,
            1600,
            900,
            vec![0],
            vec![6400],
            1,
            FOURCC_XB24,
            1600,
            900,
            0,
            false,
        )
        .is_none());
    }

    #[test]
    fn sw_framebuffer_converts_x8r8g8b8_and_applies_partial_update() {
        let mut fb = SwFramebuffer::default();
        let src = [10u8, 20, 30, 0, 40, 50, 60, 0];
        assert!(fb.apply_scanout(2, 1, 8, 0x2002_0888, &src));
        assert_eq!(fb.rgba, vec![30, 20, 10, 255, 60, 50, 40, 255]);

        let patch = [200u8, 100, 50, 0];
        assert!(fb.apply_update(1, 0, 1, 1, 4, 0x2002_0888, &patch));
        assert_eq!(fb.rgba, vec![30, 20, 10, 255, 50, 100, 200, 255]);
    }

    fn make_dmabuf(width: u32) -> FrameEvent {
        FrameEvent::Dmabuf(
            sanitize_dmabuf_frame(
                vec![dummy_fd()],
                0,
                0,
                width,
                100,
                vec![0],
                vec![width * 4],
                1,
                FOURCC_XB24,
                width,
                100,
                0,
                false,
            )
            .expect("valid dmabuf"),
        )
    }

    #[test]
    fn frame_mailbox_keeps_latest_frame_and_counts_overwritten_drops() {
        let mb = FrameMailbox::new();
        mb.push(make_dmabuf(100));
        assert_eq!(mb.dropped_count(), 0);
        mb.push(make_dmabuf(200));
        assert_eq!(mb.dropped_count(), 1);
        mb.push(make_dmabuf(300));
        assert_eq!(mb.dropped_count(), 2);

        let f1 = mb.take().latest_frame;
        let f2 = mb.take().latest_frame;
        assert!(matches!(f1, Some(FrameEvent::Dmabuf(d)) if d.width == 300));
        assert!(f2.is_none());
    }

    #[test]
    fn frame_mailbox_waker_fires_only_when_armed_and_avoids_lost_wakeup() {
        let mb = FrameMailbox::new();
        let hits = Arc::new(AtomicU64::new(0));
        let hits_cb = Arc::clone(&hits);
        mb.set_waker(Some(Arc::new(move || {
            hits_cb.fetch_add(1, Ordering::Relaxed);
        })));

        // Unarmed push must not invoke waker.
        mb.push(make_dmabuf(100));
        assert_eq!(hits.load(Ordering::Relaxed), 0);

        // Arming with a pending frame must refuse to sleep.
        assert!(!mb.arm_waker());
        assert!(mb.has_pending());

        // Drain, arm cleanly, then push triggers exactly one wakeup.
        let _ = mb.take();
        assert!(!mb.has_pending());
        assert!(mb.arm_waker());
        mb.push(make_dmabuf(200));
        mb.push(make_dmabuf(300));
        assert_eq!(hits.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn frame_mailbox_tracks_back_to_back_paired_updates() {
        let mb = FrameMailbox::new();
        mb.push(make_dmabuf(100));
        mb.push(make_dmabuf(200));
        // Paired updates are clamped to 1 so bursts never trigger cascading double-paints.
        assert!(mb.consume_paired_update(Duration::from_millis(20)));
        assert!(!mb.consume_paired_update(Duration::from_millis(20)));
    }

    #[test]
    fn frame_metrics_fps_1s_live_counts_above_240_and_starts_at_zero() {
        let metrics = FrameMetrics::new();
        assert_eq!(metrics.fps_1s_live(), 0.0);

        for _ in 0..500 {
            metrics.record_frame(1920, 1440);
        }
        assert_eq!(metrics.fps_1s_live(), 500.0);
        assert_eq!(metrics.fps_1s_fast(), 500.0);

        // Deterministic rolling-window expiry check at 5ms bucket resolution.
        let det = FrameMetrics::new();
        for i in 0..1000u64 {
            det.record_frame_at_ns(1600, 900, i * 1_000_000); // 1000 Hz across 0..999 ms
        }
        assert_eq!(det.fps_1s_at_ns(999_000_000), 1000.0);
        // 500 ms later (window [500..1499 ms]), half the frames have aged out of the 1-second window.
        assert_eq!(det.fps_1s_at_ns(1_499_000_000), 500.0);
        // After > 1.2s idle decay, FPS returns cleanly to 0.
        assert_eq!(det.fps_1s_at_ns(2_300_000_000), 0.0);
    }

    #[test]
    fn frame_metrics_lock_free_handles_concurrent_readers_and_writers() {
        let metrics = Arc::new(FrameMetrics::new());
        let writer = Arc::clone(&metrics);
        let t = std::thread::spawn(move || {
            for _ in 0..2_000 {
                writer.record_frame(1600, 900);
            }
        });
        for _ in 0..200 {
            let fps = metrics.fps_1s_fast();
            assert!((0.0..=2_000.0).contains(&fps));
        }
        t.join().expect("writer thread");
        assert_eq!(metrics.snapshot().frame_count, 2_000);
        assert_eq!(metrics.fps_1s_live(), 2_000.0);
    }

    #[test]
    fn batch_multitouch_introspect_probe_and_variant_encoding() {
        let stock_xml = r#"
<node>
  <interface name="org.qemu.Display1.MultiTouch">
    <method name="SendEvent">
      <arg type="u" name="kind" direction="in"/>
      <arg type="t" name="num_slot" direction="in"/>
      <arg type="d" name="x" direction="in"/>
      <arg type="d" name="y" direction="in"/>
    </method>
  </interface>
</node>
"#;
        let patched_xml = r#"
<node>
  <interface name="org.qemu.Display1.MultiTouch">
    <method name="SendEvent">
      <arg type="u" name="kind" direction="in"/>
      <arg type="t" name="num_slot" direction="in"/>
      <arg type="d" name="x" direction="in"/>
      <arg type="d" name="y" direction="in"/>
    </method>
    <method name="SendEvents">
      <arg type="a(utdd)" name="events" direction="in"/>
    </method>
  </interface>
</node>
"#;
        let bad_sig_xml = r#"
<node>
  <interface name="org.qemu.Display1.MultiTouch">
    <method name="SendEvents">
      <arg type="a(uudd)" name="events" direction="in"/>
    </method>
  </interface>
</node>
"#;
        assert!(!introspect_supports_batch_multitouch(stock_xml));
        assert!(introspect_supports_batch_multitouch(patched_xml));
        assert!(!introspect_supports_batch_multitouch(bad_sig_xml));

        let body = encode_send_events_body(&[
            (TouchKind::Begin as u32, 0, 100.0, 200.0),
            (TouchKind::Update as u32, 1, 300.5, 400.5),
        ]);
        assert_eq!(body.type_().as_str(), "(a(utdd))");
        assert_eq!(body.child_value(0).n_children(), 2);
    }
}
