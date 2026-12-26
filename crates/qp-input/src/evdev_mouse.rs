//! Direct Linux `evdev` mouse grab backend for low-jitter aim-lock input.
//!
//! While aim-lock is active, acquiring `EVIOCGRAB` on accessible pure mouse event nodes
//! delivers raw `REL_X`/`REL_Y`, buttons, and wheel directly to `InputHandle`, bypassing
//! the Wayland compositor (`libinput`/`kwin_wayland`) and GTK4 main loop completely.
//! Motion deltas are coalesced to the engine's pan cadence (`PAN_STEP_INTERVAL_MS`, 500 Hz)
//! with zero delay on first motion from rest and immediate causal flushes before buttons
//! and wheel events.

use std::ffi::CString;
use std::fs;
use std::io;
use std::mem::size_of;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nix::libc;
use tracing::{debug, info, warn};

use crate::sink::{HostInputEvent, HostMouseButton};
use crate::worker::InputHandle;

const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;

const SYN_REPORT: u16 = 0;
const SYN_DROPPED: u16 = 3;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_HWHEEL: u16 = 0x06;
const REL_WHEEL: u16 = 0x08;
const REL_WHEEL_HI_RES: u16 = 0x0b;
const REL_HWHEEL_HI_RES: u16 = 0x0c;

const KEY_ENTER: usize = 28;
const KEY_A: usize = 30;
const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;
const BTN_SIDE: u16 = 0x113;
const BTN_EXTRA: u16 = 0x114;
const BTN_TOOL_FINGER: usize = 0x145;

const ABS_X: usize = 0x00;
const ABS_MT_POSITION_X: usize = 0x35;

/// `EVIOCGRAB = _IOW('E', 0x90, int)` from `<linux/input.h>`.
const EVIOCGRAB: libc::Ioctl = 0x4004_4590_u32 as libc::Ioctl;
/// Length in bytes covering `KEY_MAX + 1` (768 bits = 96 bytes).
const KEY_BITMAP_BYTES: usize = 96;
/// `EVIOCGKEY(96) = _IOC(_IOC_READ, 'E', 0x18, 96)` from `<linux/input.h>`.
const EVIOCGKEY_96: libc::Ioctl = 0x8060_4518_u32 as libc::Ioctl;

const HI_RES_WHEEL_UNIT: f64 = 120.0;
const READ_BATCH_EVENTS: usize = 64;

static LOGGED_EACCES_HINT: AtomicBool = AtomicBool::new(false);

#[repr(C)]
#[derive(Clone, Copy)]
struct RawInputEvent {
    time: libc::timeval,
    type_: u16,
    code: u16,
    value: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MouseDeviceCandidate {
    pub path: PathBuf,
    pub name: String,
    pub event_num: u32,
}

/// Checks whether a bit is set in a Linux sysfs hex capability bitmap (`capabilities/{rel,key,abs}`).
/// Linux prints `unsigned long` hex words in MSB-first order separated by spaces.
pub(crate) fn sysfs_bitmap_has_bit(raw: &str, bit: usize) -> bool {
    let word_bits = usize::BITS as usize;
    let words: Vec<&str> = raw.split_whitespace().collect();
    let word_from_lsb = bit / word_bits;
    let bit_in_word = bit % word_bits;
    if word_from_lsb >= words.len() {
        return false;
    }
    let word_str = words[words.len() - 1 - word_from_lsb];
    usize::from_str_radix(word_str, 16)
        .map(|w| (w & (1usize << bit_in_word)) != 0)
        .unwrap_or(false)
}

/// Returns `true` only for dedicated relative pointer mice (has `REL_X`, `REL_Y`, and `BTN_LEFT`;
/// excludes keyboards, combo keyboard/mouse nodes, touchpads, and touchscreens so grab never
/// steals keyboard shortcuts or absolute touch devices).
pub(crate) fn is_pure_mouse_capabilities(rel: &str, key: &str, abs: &str) -> bool {
    let has_xy = sysfs_bitmap_has_bit(rel, REL_X as usize)
        && sysfs_bitmap_has_bit(rel, REL_Y as usize);
    let has_left = sysfs_bitmap_has_bit(key, BTN_LEFT as usize);
    if !has_xy || !has_left {
        return false;
    }
    let has_keyboard_keys =
        sysfs_bitmap_has_bit(key, KEY_A) || sysfs_bitmap_has_bit(key, KEY_ENTER);
    if has_keyboard_keys {
        return false;
    }
    let is_multitouch_or_touchpad = sysfs_bitmap_has_bit(abs, ABS_MT_POSITION_X)
        || (sysfs_bitmap_has_bit(abs, ABS_X) && sysfs_bitmap_has_bit(key, BTN_TOOL_FINGER));
    !is_multitouch_or_touchpad
}

fn discover_mouse_candidates(sys_input_root: &Path, dev_input_root: &Path) -> Vec<MouseDeviceCandidate> {
    let Ok(entries) = fs::read_dir(sys_input_root) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        let Some(num_str) = name_str.strip_prefix("event") else {
            continue;
        };
        if num_str.is_empty() || !num_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(event_num) = num_str.parse::<u32>() else {
            continue;
        };
        let dev_dir = entry.path().join("device");
        let caps_dir = dev_dir.join("capabilities");
        let rel = fs::read_to_string(caps_dir.join("rel")).unwrap_or_default();
        let key = fs::read_to_string(caps_dir.join("key")).unwrap_or_default();
        let abs = fs::read_to_string(caps_dir.join("abs")).unwrap_or_default();
        if !is_pure_mouse_capabilities(&rel, &key, &abs) {
            continue;
        }
        let dev_name = fs::read_to_string(dev_dir.join("name"))
            .unwrap_or_else(|_| name_str.to_string())
            .trim()
            .to_string();
        found.push(MouseDeviceCandidate {
            path: dev_input_root.join(name_str),
            name: dev_name,
            event_num,
        });
    }
    found.sort_by_key(|c| c.event_num);
    found
}

fn map_evdev_button(code: u16) -> Option<(HostMouseButton, u8)> {
    match code {
        BTN_LEFT => Some((HostMouseButton::Left, 1 << 0)),
        BTN_RIGHT => Some((HostMouseButton::Right, 1 << 1)),
        BTN_MIDDLE => Some((HostMouseButton::Middle, 1 << 2)),
        BTN_SIDE => Some((HostMouseButton::Aux1, 1 << 3)),
        BTN_EXTRA => Some((HostMouseButton::Aux2, 1 << 4)),
        _ => None,
    }
}

const ALL_TRACKED_BUTTONS: [(u16, HostMouseButton, u8); 5] = [
    (BTN_LEFT, HostMouseButton::Left, 1 << 0),
    (BTN_RIGHT, HostMouseButton::Right, 1 << 1),
    (BTN_MIDDLE, HostMouseButton::Middle, 1 << 2),
    (BTN_SIDE, HostMouseButton::Aux1, 1 << 3),
    (BTN_EXTRA, HostMouseButton::Aux2, 1 << 4),
];

fn key_bitmap_has_bit(bitmap: &[u8; KEY_BITMAP_BYTES], code: u16) -> bool {
    let idx = (code as usize) / 8;
    let bit = (code as usize) % 8;
    idx < bitmap.len() && (bitmap[idx] & (1u8 << bit)) != 0
}

fn read_pressed_mouse_mask(fd: RawFd) -> Option<u8> {
    let mut bitmap = [0u8; KEY_BITMAP_BYTES];
    // SAFETY: EVIOCGKEY_96 writes up to KEY_BITMAP_BYTES bytes into `bitmap`.
    let rc = unsafe { libc::ioctl(fd, EVIOCGKEY_96, bitmap.as_mut_ptr()) };
    if rc < 0 {
        return None;
    }
    let mut mask = 0u8;
    for &(code, _, bit) in &ALL_TRACKED_BUTTONS {
        if key_bitmap_has_bit(&bitmap, code) {
            mask |= bit;
        }
    }
    Some(mask)
}

/// RAII wrapper for a grabbed `evdev` fd: always releases `EVIOCGRAB` and closes the fd on drop.
struct GrabbedEvdevFd {
    fd: RawFd,
    path: PathBuf,
    name: String,
    parser: EvdevDeviceParser,
}

impl GrabbedEvdevFd {
    fn open_and_grab(candidate: &MouseDeviceCandidate) -> Result<Self, io::Error> {
        let cpath = CString::new(candidate.path.as_os_str().as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid evdev path"))?;
        // SAFETY: cpath is a valid NUL-terminated path; O_NONBLOCK | O_CLOEXEC prevents blocking and fd leaks.
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDONLY | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        // Skip grabbing if a mouse button is currently held down so libinput/kwin never misses
        // the matching physical button release.
        if read_pressed_mouse_mask(fd).is_some_and(|mask| mask != 0) {
            // SAFETY: fd is a valid open descriptor owned exclusively by this function.
            unsafe {
                libc::close(fd);
            }
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "mouse button currently held",
            ));
        }

        // SAFETY: EVIOCGRAB takes a C integer flag (1 = grab); fd is valid.
        let grab_rc = unsafe { libc::ioctl(fd, EVIOCGRAB, 1 as libc::c_int) };
        if grab_rc < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: fd is valid and ungrabbed.
            unsafe {
                libc::close(fd);
            }
            return Err(err);
        }

        // Drain any pre-lock buffered events so stale movement never jumps the camera on lock.
        let mut discard = [RawInputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            type_: 0,
            code: 0,
            value: 0,
        }; READ_BATCH_EVENTS];
        loop {
            // SAFETY: `discard` is a valid aligned buffer of `RawInputEvent`.
            let n = unsafe {
                libc::read(
                    fd,
                    discard.as_mut_ptr().cast::<libc::c_void>(),
                    size_of::<RawInputEvent>() * discard.len(),
                )
            };
            if n <= 0 {
                break;
            }
        }

        Ok(Self {
            fd,
            path: candidate.path.clone(),
            name: candidate.name.clone(),
            parser: EvdevDeviceParser::new(),
        })
    }
}

impl Drop for GrabbedEvdevFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: Best-effort EVIOCGRAB release (0) followed by close on owned valid fd.
            unsafe {
                let _ = libc::ioctl(self.fd, EVIOCGRAB, 0 as libc::c_int);
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

struct WakeupEventFd {
    fd: RawFd,
}

impl WakeupEventFd {
    fn new() -> io::Result<Self> {
        // SAFETY: eventfd with EFD_NONBLOCK | EFD_CLOEXEC takes plain integers.
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { fd })
    }

    fn signal(&self) {
        let val: u64 = 1;
        // SAFETY: writing an 8-byte u64 to an eventfd is the documented Linux ABI.
        unsafe {
            let _ = libc::write(
                self.fd,
                (&val as *const u64).cast::<libc::c_void>(),
                size_of::<u64>(),
            );
        }
    }

    fn raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for WakeupEventFd {
    fn drop(&mut self) {
        if self.fd >= 0 {
            // SAFETY: self.fd is exclusively owned by WakeupEventFd.
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

/// Fixed-capacity inline button buffer avoiding heap allocation on every mouse click.
pub(crate) const MAX_FRAME_BUTTONS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameButtons {
    entries: [(HostMouseButton, bool); MAX_FRAME_BUTTONS],
    len: u8,
}

impl Default for FrameButtons {
    fn default() -> Self {
        Self {
            entries: [(HostMouseButton::Left, false); MAX_FRAME_BUTTONS],
            len: 0,
        }
    }
}

impl FrameButtons {
    pub(crate) fn push(&mut self, btn: HostMouseButton, down: bool) {
        let idx = self.len as usize;
        if idx < MAX_FRAME_BUTTONS {
            self.entries[idx] = (btn, down);
            self.len += 1;
        }
    }

    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub(crate) fn as_slice(&self) -> &[(HostMouseButton, bool)] {
        &self.entries[..self.len as usize]
    }

    #[cfg(test)]
    pub(crate) fn from_slice(items: &[(HostMouseButton, bool)]) -> Self {
        let mut out = Self::default();
        for &(b, d) in items {
            out.push(b, d);
        }
        out
    }
}

/// Completed evdev `SYN_REPORT` packet ready to feed into the coalescer and input handle.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct ParsedEvdevFrame {
    pub dx: f64,
    pub dy: f64,
    pub buttons: FrameButtons,
    pub scroll_dx: f64,
    pub scroll_dy: f64,
}

/// Stateful per-device `evdev` event decoder tracking `SYN_REPORT` framing, `REL_WHEEL_HI_RES`
/// deduplication, and held mouse button bitmask for guaranteed clean release.
#[derive(Debug, Default)]
pub(crate) struct EvdevDeviceParser {
    frame_dx: i32,
    frame_dy: i32,
    frame_wheel: i32,
    frame_wheel_hi_res: i32,
    saw_wheel_hi_res: bool,
    frame_hwheel: i32,
    frame_hwheel_hi_res: i32,
    saw_hwheel_hi_res: bool,
    frame_buttons: FrameButtons,
    pressed_mask: u8,
}

#[derive(Debug, PartialEq)]
pub(crate) enum EvdevFeedResult {
    None,
    Frame(ParsedEvdevFrame),
    Dropped,
}

impl EvdevDeviceParser {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn feed(&mut self, type_: u16, code: u16, value: i32) -> EvdevFeedResult {
        match type_ {
            EV_REL => {
                match code {
                    REL_X => self.frame_dx = self.frame_dx.saturating_add(value),
                    REL_Y => self.frame_dy = self.frame_dy.saturating_add(value),
                    REL_WHEEL => self.frame_wheel = self.frame_wheel.saturating_add(value),
                    REL_WHEEL_HI_RES => {
                        self.saw_wheel_hi_res = true;
                        self.frame_wheel_hi_res = self.frame_wheel_hi_res.saturating_add(value);
                    }
                    REL_HWHEEL => self.frame_hwheel = self.frame_hwheel.saturating_add(value),
                    REL_HWHEEL_HI_RES => {
                        self.saw_hwheel_hi_res = true;
                        self.frame_hwheel_hi_res = self.frame_hwheel_hi_res.saturating_add(value);
                    }
                    _ => {}
                }
                EvdevFeedResult::None
            }
            EV_KEY => {
                if value == 0 || value == 1 {
                    if let Some((btn, bit)) = map_evdev_button(code) {
                        let down = value == 1;
                        if down {
                            self.pressed_mask |= bit;
                        } else {
                            self.pressed_mask &= !bit;
                        }
                        self.frame_buttons.push(btn, down);
                    }
                }
                EvdevFeedResult::None
            }
            EV_SYN if code == SYN_REPORT => {
                // Match GTK4 EventControllerScroll sign convention: evdev REL_WHEEL > 0 is scroll UP,
                // while GTK4 emits negative dy for scroll UP.
                let v_wheel = if self.saw_wheel_hi_res {
                    self.frame_wheel_hi_res as f64 / HI_RES_WHEEL_UNIT
                } else {
                    self.frame_wheel as f64
                };
                let h_wheel = if self.saw_hwheel_hi_res {
                    self.frame_hwheel_hi_res as f64 / HI_RES_WHEEL_UNIT
                } else {
                    self.frame_hwheel as f64
                };
                let frame = ParsedEvdevFrame {
                    dx: self.frame_dx as f64,
                    dy: self.frame_dy as f64,
                    buttons: self.frame_buttons,
                    scroll_dx: h_wheel,
                    scroll_dy: -v_wheel,
                };
                self.reset_partial_frame();
                EvdevFeedResult::Frame(frame)
            }
            EV_SYN if code == SYN_DROPPED => {
                self.reset_partial_frame();
                EvdevFeedResult::Dropped
            }
            _ => EvdevFeedResult::None,
        }
    }

    pub(crate) fn reconcile_buttons_after_drop(&mut self, actual_mask: u8) -> Vec<(HostMouseButton, bool)> {
        let mut transitions = Vec::new();
        for &(_, btn, bit) in &ALL_TRACKED_BUTTONS {
            let was_down = (self.pressed_mask & bit) != 0;
            let is_down = (actual_mask & bit) != 0;
            if was_down != is_down {
                transitions.push((btn, is_down));
            }
        }
        self.pressed_mask = actual_mask;
        transitions
    }

    pub(crate) fn drain_held_releases(&mut self) -> Vec<HostMouseButton> {
        let mut releases = Vec::new();
        for &(_, btn, bit) in &ALL_TRACKED_BUTTONS {
            if (self.pressed_mask & bit) != 0 {
                releases.push(btn);
            }
        }
        self.pressed_mask = 0;
        releases
    }

    fn reset_partial_frame(&mut self) {
        self.frame_dx = 0;
        self.frame_dy = 0;
        self.frame_wheel = 0;
        self.frame_wheel_hi_res = 0;
        self.saw_wheel_hi_res = false;
        self.frame_hwheel = 0;
        self.frame_hwheel_hi_res = 0;
        self.saw_hwheel_hi_res = false;
        self.frame_buttons.clear();
    }
}

/// Phase-locked relative motion coalescer synchronized to `PAN_STEP_INTERVAL_MS` (500 Hz).
/// First movement after rest flushes immediately (0 ms added latency); subsequent bursts
/// accumulate losslessly and flush at exact interval boundaries or immediately before button/scroll barriers.
#[derive(Debug)]
pub(crate) struct EvdevMotionCoalescer {
    interval: Duration,
    pending_dx: f64,
    pending_dy: f64,
    last_flush_at: Option<Instant>,
}

impl EvdevMotionCoalescer {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            pending_dx: 0.0,
            pending_dy: 0.0,
            last_flush_at: None,
        }
    }

    pub(crate) fn set_interval(&mut self, interval: Duration) {
        self.interval = interval;
    }

    pub(crate) fn push_delta(&mut self, dx: f64, dy: f64) {
        self.pending_dx += dx;
        self.pending_dy += dy;
    }

    pub(crate) fn has_pending(&self) -> bool {
        self.pending_dx != 0.0 || self.pending_dy != 0.0
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        if !self.has_pending() {
            return None;
        }
        self.last_flush_at.map(|t| t + self.interval)
    }

    /// Flushes accumulated motion immediately (used before button/scroll barriers).
    pub(crate) fn flush_now(&mut self, now: Instant) -> Option<(f64, f64)> {
        if !self.has_pending() {
            return None;
        }
        let dx = self.pending_dx;
        let dy = self.pending_dy;
        self.pending_dx = 0.0;
        self.pending_dy = 0.0;
        self.advance_flush_clock(now);
        Some((dx, dy))
    }

    /// Flushes accumulated motion only when the pacing interval has elapsed (or on first move after rest).
    pub(crate) fn flush_if_due(&mut self, now: Instant) -> Option<(f64, f64)> {
        if !self.has_pending() {
            return None;
        }
        let due = self.last_flush_at.is_none_or(|t| now >= t + self.interval);
        if !due {
            return None;
        }
        let dx = self.pending_dx;
        let dy = self.pending_dy;
        self.pending_dx = 0.0;
        self.pending_dy = 0.0;
        self.advance_flush_clock(now);
        Some((dx, dy))
    }

    fn advance_flush_clock(&mut self, now: Instant) {
        self.last_flush_at = Some(match self.last_flush_at {
            Some(prev) => {
                let target = prev + self.interval;
                if now >= target && now < target + self.interval {
                    target
                } else {
                    now
                }
            }
            None => now,
        });
    }
}

/// Active exclusive `evdev` mouse grab owned while FPS aim-lock is engaged.
/// Dropping this handle synchronously wakes the reader thread, releases `EVIOCGRAB`,
/// emits releases for any buttons held across unlock, and closes all device descriptors.
pub struct EvdevMouseGrab {
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    wakeup: Arc<WakeupEventFd>,
    thread: Option<JoinHandle<()>>,
    drained: crossbeam_channel::Receiver<()>,
    grabbed_devices: Vec<String>,
}

impl EvdevMouseGrab {
    /// Attempts to exclusively grab all accessible pure mouse `evdev` nodes and stream
    /// coalesced motion, buttons, and scroll directly to `input_handle`.
    /// Returns `None` cleanly if no mouse device is readable (e.g. missing `uaccess`/`input` permissions)
    /// or if a mouse button is currently held down.
    pub fn try_acquire(
        input_handle: InputHandle,
        on_thread_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> Option<Self> {
        let candidates = discover_mouse_candidates(Path::new("/sys/class/input"), Path::new("/dev/input"));
        if candidates.is_empty() {
            return None;
        }

        let mut grabbed = Vec::new();
        let mut permission_denied_paths = Vec::new();
        let mut deferred_button_held = false;

        for cand in &candidates {
            match GrabbedEvdevFd::open_and_grab(cand) {
                Ok(dev) => grabbed.push(dev),
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    permission_denied_paths.push(cand.path.display().to_string());
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    deferred_button_held = true;
                    debug!(path = %cand.path.display(), "deferring evdev grab while mouse button is pressed");
                }
                Err(err) => {
                    debug!(path = %cand.path.display(), ?err, "skipping evdev mouse candidate");
                }
            }
        }

        if grabbed.is_empty() {
            if !permission_denied_paths.is_empty()
                && !deferred_button_held
                && !LOGGED_EACCES_HINT.swap(true, Ordering::Relaxed)
            {
                info!(
                    devices = ?permission_denied_paths,
                    "direct evdev mouse grab unavailable (permission denied); using Wayland pointer lock fallback"
                );
            }
            return None;
        }

        let wakeup = match WakeupEventFd::new() {
            Ok(w) => Arc::new(w),
            Err(err) => {
                warn!(?err, "failed to create eventfd for evdev mouse reader; falling back to Wayland");
                return None;
            }
        };

        let grabbed_devices: Vec<String> = grabbed
            .iter()
            .map(|d| format!("{} ({})", d.name, d.path.display()))
            .collect();
        info!(devices = ?grabbed_devices, "acquired direct evdev mouse grab for aim-lock");

        let stop_flag = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let (drain_tx, drained) = crossbeam_channel::bounded(1);
        let thr_stop = Arc::clone(&stop_flag);
        let thr_alive = Arc::clone(&alive);
        let thr_wakeup = Arc::clone(&wakeup);
        let coalesce_interval = input_handle.pan_interval();

        let thread = match thread::Builder::new()
            .name("qp-evdev-mouse".to_string())
            .spawn(move || {
                if let Some(hook) = on_thread_start {
                    hook();
                }
                run_evdev_loop(
                    grabbed,
                    input_handle,
                    thr_stop,
                    thr_alive,
                    thr_wakeup,
                    coalesce_interval,
                    drain_tx,
                );
            }) {
            Ok(handle) => handle,
            Err(err) => {
                warn!(?err, "failed to spawn qp-evdev-mouse thread");
                return None;
            }
        };

        Some(Self {
            stop_flag,
            alive,
            wakeup,
            thread: Some(thread),
            drained,
            grabbed_devices,
        })
    }

    /// Returns `true` while the evdev reader thread is still running with at least one live mouse.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// Human-readable names of the grabbed mouse devices.
    pub fn grabbed_devices(&self) -> &[String] {
        &self.grabbed_devices
    }

    /// Stop forwarding input and queue all held button releases before returning.
    /// Keep this handle until teardown finishes so GTK need not wait for EVIOCGRAB.
    pub fn stop_input(&mut self) {
        if !self.stop_flag.swap(true, Ordering::AcqRel) {
            self.wakeup.signal();
            // Disconnection also unblocks us if the reader panics.
            let _ = self.drained.recv();
        }
    }

    pub fn teardown_finished(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn release_sync(&mut self) {
        self.stop_input();
        if let Some(join) = self.thread.take() {
            if let Err(err) = join.join() {
                warn!(?err, "qp-evdev-mouse thread panicked during release");
            }
        }
        self.alive.store(false, Ordering::Release);
    }
}

impl Drop for EvdevMouseGrab {
    fn drop(&mut self) {
        self.release_sync();
    }
}

fn dispatch_frame(
    frame: ParsedEvdevFrame,
    now: Instant,
    coalescer: &mut EvdevMotionCoalescer,
    handle: &InputHandle,
) -> bool {
    if frame.dx != 0.0 || frame.dy != 0.0 {
        coalescer.push_delta(frame.dx, frame.dy);
    }
    let has_scroll = frame.scroll_dx.abs() > f64::EPSILON || frame.scroll_dy.abs() > f64::EPSILON;
    let has_barrier = !frame.buttons.is_empty() || has_scroll;
    if has_barrier {
        if let Some((dx, dy)) = coalescer.flush_now(now) {
            if handle.send(HostInputEvent::MouseMoveRelPaced { dx, dy }).is_err() {
                return false;
            }
        }
        for &(button, down) in frame.buttons.as_slice() {
            if handle
                .send(HostInputEvent::MouseButton {
                    button,
                    down,
                    x: 0.0,
                    y: 0.0,
                })
                .is_err()
            {
                return false;
            }
        }
        if has_scroll
            && handle
                .send(HostInputEvent::Scroll {
                    dx: frame.scroll_dx,
                    dy: frame.scroll_dy,
                })
                .is_err()
        {
            return false;
        }
    } else if let Some((dx, dy)) = coalescer.flush_if_due(now) {
        if handle.send(HostInputEvent::MouseMoveRelPaced { dx, dy }).is_err() {
            return false;
        }
    }
    true
}

fn run_evdev_loop(
    mut devices: Vec<GrabbedEvdevFd>,
    handle: InputHandle,
    stop_flag: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    wakeup: Arc<WakeupEventFd>,
    coalesce_interval: Duration,
    drain_tx: crossbeam_channel::Sender<()>,
) {
    let mut coalescer = EvdevMotionCoalescer::new(coalesce_interval);
    let mut pollfds: Vec<libc::pollfd> = Vec::with_capacity(devices.len() + 1);
    let mut read_buf = [RawInputEvent {
        time: libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        },
        type_: 0,
        code: 0,
        value: 0,
    }; READ_BATCH_EVENTS];
    let mut channel_open = true;
    let mut last_now: Option<Instant> = None;

    while !stop_flag.load(Ordering::Acquire) && !devices.is_empty() && channel_open {
        coalescer.set_interval(handle.pan_interval());
        pollfds.clear();
        pollfds.push(libc::pollfd {
            fd: wakeup.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        });
        for dev in &devices {
            pollfds.push(libc::pollfd {
                fd: dev.fd,
                events: libc::POLLIN,
                revents: 0,
            });
        }

        let timeout_ts = coalescer.next_deadline().map(|dl| {
            let base = last_now.unwrap_or_else(Instant::now);
            let rem = dl.saturating_duration_since(base);
            libc::timespec {
                tv_sec: rem.as_secs() as libc::time_t,
                tv_nsec: rem.subsec_nanos() as libc::c_long,
            }
        });
        let timeout_ptr = timeout_ts
            .as_ref()
            .map_or(std::ptr::null(), |ts| ts as *const libc::timespec);

        // SAFETY: `pollfds` and optional `timeout_ptr` are valid for the duration of `ppoll`.
        let rc = unsafe {
            libc::ppoll(
                pollfds.as_mut_ptr(),
                pollfds.len() as libc::nfds_t,
                timeout_ptr,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            warn!(?err, "ppoll failed in qp-evdev-mouse loop");
            break;
        }
        if stop_flag.load(Ordering::Acquire) || (pollfds[0].revents & libc::POLLIN) != 0 {
            break;
        }

        let now = Instant::now();
        last_now = Some(now);
        if rc > 0 {
            let mut dead_indices = Vec::new();
            for (idx, dev) in devices.iter_mut().enumerate() {
                let revents = pollfds[idx + 1].revents;
                if (revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                    dead_indices.push(idx);
                    continue;
                }
                if (revents & libc::POLLIN) == 0 {
                    continue;
                }
                loop {
                    // SAFETY: `read_buf` is valid writable memory for `READ_BATCH_EVENTS` entries.
                    let bytes = unsafe {
                        libc::read(
                            dev.fd,
                            read_buf.as_mut_ptr().cast::<libc::c_void>(),
                            size_of::<RawInputEvent>() * read_buf.len(),
                        )
                    };
                    if bytes < 0 {
                        let err = io::Error::last_os_error();
                        if err.kind() == io::ErrorKind::WouldBlock {
                            break;
                        }
                        if err.kind() == io::ErrorKind::Interrupted {
                            continue;
                        }
                        warn!(path = %dev.path.display(), ?err, "evdev mouse read failed; detaching device");
                        dead_indices.push(idx);
                        break;
                    }
                    if bytes == 0 {
                        dead_indices.push(idx);
                        break;
                    }
                    let count = (bytes as usize) / size_of::<RawInputEvent>();
                    for ev in &read_buf[..count] {
                        match dev.parser.feed(ev.type_, ev.code, ev.value) {
                            EvdevFeedResult::None => {}
                            EvdevFeedResult::Frame(frame) => {
                                if !dispatch_frame(frame, now, &mut coalescer, &handle) {
                                    channel_open = false;
                                    break;
                                }
                            }
                            EvdevFeedResult::Dropped => {
                                if let Some(mask) = read_pressed_mouse_mask(dev.fd) {
                                    for (button, down) in dev.parser.reconcile_buttons_after_drop(mask) {
                                        if handle
                                            .send(HostInputEvent::MouseButton {
                                                button,
                                                down,
                                                x: 0.0,
                                                y: 0.0,
                                            })
                                            .is_err()
                                        {
                                            channel_open = false;
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if !channel_open || count < read_buf.len() {
                        break;
                    }
                }
            }

            // Remove disconnected devices in reverse index order and release any held buttons.
            for idx in dead_indices.into_iter().rev() {
                let mut dev = devices.remove(idx);
                for button in dev.parser.drain_held_releases() {
                    let _ = handle.send(HostInputEvent::MouseButton {
                        button,
                        down: false,
                        x: 0.0,
                        y: 0.0,
                    });
                }
                debug!(path = %dev.path.display(), "detached disconnected evdev mouse");
            }
        }

        if channel_open {
            if let Some((dx, dy)) = coalescer.flush_if_due(now) {
                if handle.send(HostInputEvent::MouseMoveRelPaced { dx, dy }).is_err() {
                    channel_open = false;
                }
            }
        }
    }

    // Release any buttons still held when unlocking so guest fire/scope never sticks.
    for dev in &mut devices {
        for button in dev.parser.drain_held_releases() {
            let _ = handle.send(HostInputEvent::MouseButton {
                button,
                down: false,
                x: 0.0,
                y: 0.0,
            });
        }
    }
    alive.store(false, Ordering::Release);
    let _ = drain_tx.send(());
    // Dropping `devices` invokes `GrabbedEvdevFd::drop` -> EVIOCGRAB(0) + close.
    drop(devices);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_input_drains_buttons_before_slow_teardown() {
        let (tx, drained) = crossbeam_channel::bounded(1);
        let (finish, wait) = crossbeam_channel::bounded(1);
        let wakeup = Arc::new(WakeupEventFd::new().unwrap());
        let reader = Arc::clone(&wakeup);
        let thread = thread::spawn(move || {
            let mut fd = libc::pollfd { fd: reader.raw_fd(), events: libc::POLLIN, revents: 0 };
            // SAFETY: fd refers to the live eventfd held by reader.
            assert_eq!(unsafe { libc::poll(&mut fd, 1, 2000) }, 1);
            tx.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(2)).unwrap();
        });
        let mut grab = EvdevMouseGrab {
            stop_flag: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
            wakeup,
            thread: Some(thread),
            drained,
            grabbed_devices: Vec::new(),
        };
        grab.stop_input();
        assert!(!grab.teardown_finished());
        finish.send(()).unwrap();
        grab.release_sync();
        assert!(grab.teardown_finished());
    }

    #[test]
    fn sysfs_bitmap_decodes_msb_first_words_and_classifies_real_devices() {
        // Real host Compx 2.4G Wireless 8K Receiver mouse (event15/event16)
        assert!(is_pure_mouse_capabilities("1943", "1f0000 0 0 0 0", "0"));
        // Real host Compx keyboard (event8): no REL_X/REL_Y, has keyboard keys
        assert!(!is_pure_mouse_capabilities(
            "0",
            "1000000000007 ff9f207ac14057ff febeffdfffefffff fffffffffffffffe",
            "0"
        ));
        // Real host Compx consumer control (event11): HWHEEL only, no REL_X/REL_Y
        assert!(!is_pure_mouse_capabilities("1040", "1f0000 0 0 0 0", "100000000"));
        // Combo keyboard + mouse node (has KEY_A = bit 30 AND BTN_LEFT = bit 272): must reject
        assert!(!is_pure_mouse_capabilities("3", "10000 0 0 0 40000000", "0"));
        // Multitouch touchpad (has ABS_MT_POSITION_X = bit 53): must reject
        assert!(!is_pure_mouse_capabilities("3", "1f0000 0 0 0 0", "20000000000000"));
        // Single-touch touchpad (ABS_X = bit 0 + BTN_TOOL_FINGER = bit 325 = word 5 bit 5): must reject
        assert!(!is_pure_mouse_capabilities("3", "20 1f0000 0 0 0 0", "3"));
    }

    #[test]
    fn evdev_parser_decodes_motion_buttons_hires_wheel_and_drop_resync() {
        let mut p = EvdevDeviceParser::new();
        assert_eq!(p.feed(EV_REL, REL_X, 7), EvdevFeedResult::None);
        assert_eq!(p.feed(EV_REL, REL_Y, -4), EvdevFeedResult::None);
        assert_eq!(p.feed(EV_KEY, BTN_LEFT, 1), EvdevFeedResult::None);
        // Repeat (value=2) must be ignored.
        assert_eq!(p.feed(EV_KEY, BTN_LEFT, 2), EvdevFeedResult::None);
        // Both hi-res and legacy wheel in same frame must not double-count.
        assert_eq!(p.feed(EV_REL, REL_WHEEL_HI_RES, 120), EvdevFeedResult::None);
        assert_eq!(p.feed(EV_REL, REL_WHEEL, 1), EvdevFeedResult::None);
        let EvdevFeedResult::Frame(frame) = p.feed(EV_SYN, SYN_REPORT, 0) else {
            panic!("expected SYN_REPORT frame");
        };
        assert_eq!(frame.dx, 7.0);
        assert_eq!(frame.dy, -4.0);
        assert_eq!(frame.buttons.as_slice(), &[(HostMouseButton::Left, true)]);
        // evdev +1 (scroll UP) -> GTK4 -1.0 (scroll UP).
        assert!((frame.scroll_dy + 1.0).abs() < 1e-9);
        assert!((frame.scroll_dx).abs() < 1e-9);

        // SYN_DROPPED clears partial state and reconciles held buttons cleanly.
        assert_eq!(p.feed(EV_REL, REL_X, 99), EvdevFeedResult::None);
        assert_eq!(p.feed(EV_SYN, SYN_DROPPED, 0), EvdevFeedResult::Dropped);
        // Left was released, Right was pressed during drop.
        let diff = p.reconcile_buttons_after_drop(1 << 1);
        assert_eq!(
            diff,
            vec![
                (HostMouseButton::Left, false),
                (HostMouseButton::Right, true)
            ]
        );
        // Unlock releases any remaining held button.
        assert_eq!(p.drain_held_releases(), vec![HostMouseButton::Right]);
        assert!(p.drain_held_releases().is_empty());
    }

    #[test]
    fn coalescer_flushes_immediately_from_rest_then_paces_2khz_burst_losslessly() {
        let interval = Duration::from_millis(2);
        let mut c = EvdevMotionCoalescer::new(interval);
        let t0 = Instant::now();

        // First packet from rest flushes with 0 ms delay.
        c.push_delta(3.0, -1.0);
        assert_eq!(c.flush_if_due(t0), Some((3.0, -1.0)));

        // Four 2000 Hz packets inside the 2 ms window accumulate losslessly.
        c.push_delta(2.0, 1.0);
        assert_eq!(c.flush_if_due(t0 + Duration::from_micros(500)), None);
        c.push_delta(4.0, -2.0);
        assert_eq!(c.flush_if_due(t0 + Duration::from_micros(1000)), None);
        c.push_delta(1.0, 3.0);
        assert_eq!(c.flush_if_due(t0 + Duration::from_micros(1500)), None);
        assert_eq!(c.next_deadline(), Some(t0 + interval));

        // Exact 2 ms boundary emits exact sum of all buffered deltas.
        assert_eq!(c.flush_if_due(t0 + interval), Some((7.0, 2.0)));
        assert!(!c.has_pending());

        // Causal barrier (button press) flushes early without losing counts.
        c.push_delta(-5.0, 2.0);
        assert_eq!(
            c.flush_now(t0 + interval + Duration::from_micros(500)),
            Some((-5.0, 2.0))
        );
        assert!(!c.has_pending());
    }

    #[test]
    fn raw_input_event_matches_linux_abi_size() {
        assert_eq!(
            size_of::<RawInputEvent>(),
            size_of::<libc::timeval>() + 8
        );
    }

    #[test]
    fn discover_mouse_candidates_filters_sysfs_tree_and_sorts_by_event_num() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sys = dir.path().join("sys");
        let dev = dir.path().join("dev");

        let mk = |ev: &str, name: &str, rel: &str, key: &str, abs: &str| {
            let caps = sys.join(ev).join("device").join("capabilities");
            fs::create_dir_all(&caps).expect("mkdir");
            fs::write(sys.join(ev).join("device").join("name"), format!("{name}\n")).expect("name");
            fs::write(caps.join("rel"), format!("{rel}\n")).expect("rel");
            fs::write(caps.join("key"), format!("{key}\n")).expect("key");
            fs::write(caps.join("abs"), format!("{abs}\n")).expect("abs");
        };

        mk("event16", "Compx 8K Mouse", "1943", "1f0000 0 0 0 0", "0");
        mk("event4", "Jet75 Keyboard", "1040", "1000000000007 ffffffff", "0");
        mk("event2", "Compx Auxiliary Mouse", "1943", "1f0000 0 0 0 0", "0");
        mk("event20", "Synaptics TouchPad", "3", "1f0000 0 0 0 0", "20000000000000");

        let found = discover_mouse_candidates(&sys, &dev);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].event_num, 2);
        assert_eq!(found[0].path, dev.join("event2"));
        assert_eq!(found[1].event_num, 16);
        assert_eq!(found[1].path, dev.join("event16"));
    }

    #[test]
    fn dispatch_frame_flushes_pending_motion_before_button_and_scroll() {
        use parking_lot::Mutex;
        use qp_core::keymap::{
            ControlItem, ControlKind, ControlScheme, ControlSchemeFile, ExclusiveConfig,
            OverlayConfig, Point2D, RecenterConfig, SchemeOrigin, SubActionPoint,
            UnmappedKeyPolicy, SCHEMA_VERSION,
        };
        use qp_core::models::{InstanceId, LocalizedText};
        use crate::sink::{GuestInputEvent, InputSink, TouchKind, ViewportGeometry};
        use crate::worker::{InputRuntime, InputRuntimeConfig};

        struct RecSink(Arc<Mutex<Vec<GuestInputEvent>>>);
        impl InputSink for RecSink {
            fn send(&mut self, event: GuestInputEvent) -> Result<(), crate::InputError> {
                self.0.lock().push(event);
                Ok(())
            }
        }

        let file = ControlSchemeFile {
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
                overlay_opacity: 0.65,
                controls: vec![ControlItem {
                    id: "aim".to_string(),
                    category: "test".to_string(),
                    label: LocalizedText::new("aim", "aim"),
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
                        recenter: RecenterConfig {
                            edge_margin_pct: 5.0,
                            delay_ms: 2,
                        },
                        fire: Some(SubActionPoint {
                            enabled: true,
                            anchor: Some(Point2D::new(85.0, 80.0)),
                            keys: vec!["mouse:left".to_string()],
                        }),
                        free_look: None,
                        ads_modifier: None,
                        gamepad_stick: None,
                        gamepad_sensitivity: 1.0,
                        auto_disable: false,
                    },
                }],
            }],
            gamepad_settings: Default::default(),
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let mut cfg = InputRuntimeConfig::new(
            InstanceId::new("evdevtest").expect("id"),
            file,
            ViewportGeometry::new(1600, 900),
        );
        cfg.gamepad.enabled = false;
        let rt = InputRuntime::spawn(cfg, RecSink(Arc::clone(&events))).expect("spawn");
        let handle = rt.handle();
        handle.send(HostInputEvent::FocusChanged(true)).expect("focus");
        handle
            .send(HostInputEvent::KeyDown {
                key: "F1".to_string(),
                qcode: None,
            })
            .expect("lock");
        handle.flush().expect("flush lock");
        events.lock().clear();

        let mut coalescer = EvdevMotionCoalescer::new(Duration::from_millis(2));
        let t0 = Instant::now();
        // Prime coalescer clock with an initial move from rest.
        assert!(dispatch_frame(
            ParsedEvdevFrame {
                dx: 4.0,
                dy: 0.0,
                ..Default::default()
            },
            t0,
            &mut coalescer,
            &handle,
        ));
        // Buffer a motion delta 500 us later (within 2 ms pacing window -> stays buffered).
        assert!(dispatch_frame(
            ParsedEvdevFrame {
                dx: 20.0,
                dy: 0.0,
                ..Default::default()
            },
            t0 + Duration::from_micros(500),
            &mut coalescer,
            &handle,
        ));
        assert!(coalescer.has_pending());

        // Now LMB press arrives at +750 us: must flush buffered motion BEFORE fire Begin.
        assert!(dispatch_frame(
            ParsedEvdevFrame {
                dx: 10.0,
                dy: 0.0,
                buttons: FrameButtons::from_slice(&[(HostMouseButton::Left, true)]),
                ..Default::default()
            },
            t0 + Duration::from_micros(750),
            &mut coalescer,
            &handle,
        ));
        assert!(!coalescer.has_pending());
        handle.flush().expect("flush click");
        rt.shutdown();

        let recorded = events.lock();
        let fire_begin = recorded.iter().position(|e| {
            matches!(
                e,
                GuestInputEvent::Touch {
                    kind: TouchKind::Begin,
                    x_px,
                    ..
                } if (*x_px - 1360.0).abs() < 20.0
            )
        });
        assert!(
            fire_begin.is_some(),
            "expected fire Begin at 85% width (~1360px), got {recorded:?}"
        );
    }
}
