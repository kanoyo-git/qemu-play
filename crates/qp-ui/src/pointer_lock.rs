//! Native Wayland raw relative pointer lock via `zwp_pointer_constraints_v1` and
//! `zwp_relative_pointer_manager_v1`, layered safely onto GTK4's foreign `wl_display`.

use std::cell::{RefCell, UnsafeCell};
use std::os::fd::{AsFd, AsRawFd};
use std::rc::{Rc, Weak};
use std::time::Duration;

use gdk4::prelude::*;
use gdk4_wayland::prelude::WaylandSurfaceExtManual;
use gdk4_wayland::{WaylandDisplay, WaylandSeat, WaylandSurface};
use gtk4::glib;
use gtk4::glib::translate::FromGlib;
use qp_input::sink::HostInputEvent;
use qp_input::worker::InputHandle;
use qp_input::EvdevMouseGrab;
use tracing::{debug, warn};
use wayland_client::protocol::wl_pointer::{self, WlPointer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_locked_pointer_v1::{
    self, ZwpLockedPointerV1,
};
use wayland_protocols::wp::pointer_constraints::zv1::client::zwp_pointer_constraints_v1::{
    Lifetime, ZwpPointerConstraintsV1,
};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_v1::{
    self, ZwpRelativePointerV1,
};

struct DispatchState {
    constraints: Option<ZwpPointerConstraintsV1>,
    rel_manager: Option<ZwpRelativePointerManagerV1>,
    compositor_locked: bool,
    lock_pending: bool,
    received_rel_motion: bool,
    accum_dx: f64,
    accum_dy: f64,
    input_handle: Option<InputHandle>,
    evdev_grab: Option<EvdevMouseGrab>,
    releasing: Option<EvdevMouseGrab>,
}

impl DispatchState {
    fn stop_evdev(&mut self) {
        if let Some(mut grab) = self.evdev_grab.take() {
            grab.stop_input();
            self.releasing = Some(grab);
        }
    }

    fn can_grab_evdev(&mut self) -> bool {
        if self.releasing.as_ref().is_some_and(EvdevMouseGrab::teardown_finished) {
            self.releasing = None;
        }
        self.releasing.is_none()
    }
}

impl Dispatch<WlRegistry, ()> for DispatchState {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "zwp_pointer_constraints_v1" if state.constraints.is_none() => {
                    state.constraints = Some(registry.bind::<ZwpPointerConstraintsV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                "zwp_relative_pointer_manager_v1" if state.rel_manager.is_none() => {
                    state.rel_manager = Some(registry.bind::<ZwpRelativePointerManagerV1, _, _>(
                        name,
                        version.min(1),
                        qh,
                        (),
                    ));
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ZwpPointerConstraintsV1, ()> for DispatchState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpPointerConstraintsV1,
        _event: <ZwpPointerConstraintsV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpRelativePointerManagerV1, ()> for DispatchState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpRelativePointerManagerV1,
        _event: <ZwpRelativePointerManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlPointer, ()> for DispatchState {
    fn event(
        _state: &mut Self,
        _proxy: &WlPointer,
        _event: wl_pointer::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // Button, axis, and focus handling stay on GTK4's own seat pointer proxy.
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for DispatchState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => {
                state.compositor_locked = true;
                state.lock_pending = false;
                debug!("Wayland pointer lock activated by compositor");
            }
            zwp_locked_pointer_v1::Event::Unlocked => {
                state.stop_evdev();
                state.compositor_locked = false;
                state.lock_pending = false;
                state.received_rel_motion = false;
                state.accum_dx = 0.0;
                state.accum_dy = 0.0;
                debug!("Wayland pointer lock released by compositor");
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for DispatchState {
    fn event(
        state: &mut Self,
        _proxy: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if state.evdev_grab.as_ref().is_some_and(EvdevMouseGrab::is_alive) {
            return;
        }
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            let (rx, ry) = if dx_unaccel != 0.0 || dy_unaccel != 0.0 {
                (dx_unaccel, dy_unaccel)
            } else {
                (dx, dy)
            };
            if rx != 0.0 || ry != 0.0 {
                state.received_rel_motion = true;
                state.accum_dx += rx;
                state.accum_dy += ry;
            }
        }
    }
}

struct WaylandPointerLockInner {
    conn: Option<Connection>,
    queue: Option<EventQueue<DispatchState>>,
    registry: Option<WlRegistry>,
    state: DispatchState,
    wl_pointer: Option<WlPointer>,
    locked_pointer: Option<ZwpLockedPointerV1>,
    relative_pointer: Option<ZwpRelativePointerV1>,
    poll_source: Option<glib::SourceId>,
    unavailable: bool,
}

impl WaylandPointerLockInner {
    fn new() -> Self {
        Self {
            conn: None,
            queue: None,
            registry: None,
            state: DispatchState {
                constraints: None,
                rel_manager: None,
                compositor_locked: false,
                lock_pending: false,
                received_rel_motion: false,
                accum_dx: 0.0,
                accum_dy: 0.0,
                input_handle: None,
                evdev_grab: None,
                releasing: None,
            },
            wl_pointer: None,
            locked_pointer: None,
            relative_pointer: None,
            poll_source: None,
            unavailable: false,
        }
    }

    fn ensure_initialized(&mut self, display: &gdk4::Display) -> bool {
        if self.unavailable {
            return false;
        }
        if self.state.constraints.is_some() && self.state.rel_manager.is_some() {
            return true;
        }

        let Some(wl_disp) = display.downcast_ref::<WaylandDisplay>() else {
            self.unavailable = true;
            return false;
        };
        let Some(wl_display) = wl_disp.wl_display() else {
            self.unavailable = true;
            return false;
        };
        // Reuses gdk4-wayland's foreign-display Connection (owns_display = false), so dropping
        // our handle never disconnects GTK4's wl_display socket.
        let Some(backend) = wl_display.backend().upgrade() else {
            self.unavailable = true;
            return false;
        };
        let conn = Connection::from_backend(backend);
        let mut queue = conn.new_event_queue::<DispatchState>();
        let qh = queue.handle();
        let registry = wl_display.get_registry(&qh, ());

        if let Err(err) = queue.roundtrip(&mut self.state) {
            warn!(?err, "Wayland registry roundtrip failed; using cursor-delta fallback");
            drop(registry);
            self.unavailable = true;
            return false;
        }

        if self.state.constraints.is_none() || self.state.rel_manager.is_none() {
            debug!(
                has_constraints = self.state.constraints.is_some(),
                has_relative_pointer = self.state.rel_manager.is_some(),
                "Wayland compositor lacks pointer-constraints or relative-pointer globals"
            );
            if let Some(c) = self.state.constraints.take() {
                c.destroy();
            }
            if let Some(m) = self.state.rel_manager.take() {
                m.destroy();
            }
            drop(registry);
            self.unavailable = true;
            return false;
        }

        self.conn = Some(conn);
        self.queue = Some(queue);
        self.registry = Some(registry);
        true
    }

    fn release_active_lock(&mut self) {
        self.state.stop_evdev();
        if let Some(source) = self.poll_source.take() {
            source.remove();
        }
        if let Some(locked) = self.locked_pointer.take() {
            locked.destroy();
        }
        if let Some(rel) = self.relative_pointer.take() {
            rel.destroy();
        }
        if let Some(ptr) = self.wl_pointer.take() {
            if ptr.version() >= 3 {
                ptr.release();
            }
        }
        self.state.compositor_locked = false;
        self.state.lock_pending = false;
        self.state.received_rel_motion = false;
        self.state.accum_dx = 0.0;
        self.state.accum_dy = 0.0;
        self.state.input_handle = None;
        if let Some(ref conn) = self.conn {
            if let Err(err) = conn.flush() {
                debug!(?err, "failed to flush Wayland connection after pointer unlock");
            }
        }
    }

    fn has_pending_events(&self) -> bool {
        let Some(ref queue) = self.queue else {
            return false;
        };
        // prepare_read() returns None iff libwayland already has events queued on our EventQueue
        // (for example after GdkWaylandEventSource or NVIDIA eglSwapBuffers read wl_fd).
        // If it returns Some(guard), dropping immediately cancels our read reservation so GTK4
        // retains sole ownership of reading wl_fd.
        queue.prepare_read().is_none()
    }

    fn check_evdev_liveness(&mut self) {
        let detached = self.state.evdev_grab.as_ref().is_some_and(|g| !g.is_alive());
        if detached {
            self.state.stop_evdev();
        }
        let needs_wayland_rel_fallback = detached
            || (self.state.compositor_locked && self.state.evdev_grab.is_none());
        if needs_wayland_rel_fallback && self.relative_pointer.is_none() {
            if let (Some(conn), Some(queue), Some(wl_pointer), Some(rel_manager)) = (
                self.conn.as_ref(),
                self.queue.as_ref(),
                self.wl_pointer.as_ref(),
                self.state.rel_manager.as_ref(),
            ) {
                let qh = queue.handle();
                self.relative_pointer = Some(rel_manager.get_relative_pointer(wl_pointer, &qh, ()));
                let _ = conn.flush();
                if detached {
                    warn!("direct evdev mouse detached while aim-locked; switched to Wayland relative pointer fallback");
                } else {
                    debug!("compositor re-locked pointer after unlock; attached Wayland relative pointer fallback");
                }
            }
        }
    }

    fn dispatch_pending(&mut self) -> Result<usize, ()> {
        let Some(ref mut queue) = self.queue else {
            self.check_evdev_liveness();
            return Ok(0);
        };
        // GTK4 reads the Wayland socket on the main loop; calling dispatch_pending only drains
        // events already queued into libwayland for our proxies without stealing socket reads.
        let count = match queue.dispatch_pending(&mut self.state) {
            Ok(n) => n,
            Err(err) => {
                warn!(?err, "failed to dispatch pending Wayland pointer lock events; disabling native lock");
                self.unavailable = true;
                return Err(());
            }
        };
        self.check_evdev_liveness();
        // Coalesce all relative_motion events from this socket drain into a single channel send.
        if self.state.accum_dx != 0.0 || self.state.accum_dy != 0.0 {
            let dx = self.state.accum_dx;
            let dy = self.state.accum_dy;
            self.state.accum_dx = 0.0;
            self.state.accum_dy = 0.0;
            if let Some(ref handle) = self.state.input_handle {
                let _ = handle.send(HostInputEvent::MouseMoveRel { dx, dy });
            }
        }
        Ok(count)
    }
}

const WAYLAND_SOURCE_PRIORITY: i32 = 1;
const MAX_CONSECUTIVE_EMPTY_PREPARES: u32 = 8;

#[repr(C)]
struct WaylandDispatchSource {
    source: glib::ffi::GSource,
    fd_tag: glib::ffi::gpointer,
    inner: Weak<RefCell<WaylandPointerLockInner>>,
    empty_dispatches: u32,
}

struct SyncSourceFuncs(UnsafeCell<glib::ffi::GSourceFuncs>);
unsafe impl Sync for SyncSourceFuncs {}

static WAYLAND_SOURCE_FUNCS: SyncSourceFuncs = SyncSourceFuncs(UnsafeCell::new(glib::ffi::GSourceFuncs {
    prepare: Some(wl_source_prepare),
    check: Some(wl_source_check),
    dispatch: Some(wl_source_dispatch),
    finalize: Some(wl_source_finalize),
    closure_callback: None,
    closure_marshal: None,
}));

unsafe extern "C" fn wl_source_prepare(
    source: *mut glib::ffi::GSource,
    timeout: *mut std::ffi::c_int,
) -> glib::ffi::gboolean {
    let src = &mut *(source as *mut WaylandDispatchSource);
    let Some(inner_rc) = src.inner.upgrade() else {
        *timeout = 0;
        return glib::ffi::GTRUE;
    };
    let Ok(inner) = inner_rc.try_borrow() else {
        *timeout = -1;
        return glib::ffi::GFALSE;
    };
    if inner.locked_pointer.is_none() || inner.unavailable {
        *timeout = 0;
        return glib::ffi::GTRUE;
    }
    if inner.has_pending_events() {
        if src.empty_dispatches < MAX_CONSECUTIVE_EMPTY_PREPARES {
            *timeout = 0;
            return glib::ffi::GTRUE;
        }
        // Guard against spinning at 100% CPU if libwayland reports non-empty with zero events for us.
        *timeout = 2;
        return glib::ffi::GFALSE;
    }
    *timeout = -1;
    glib::ffi::GFALSE
}

unsafe extern "C" fn wl_source_check(source: *mut glib::ffi::GSource) -> glib::ffi::gboolean {
    let src = &mut *(source as *mut WaylandDispatchSource);
    let revents = glib::ffi::g_source_query_unix_fd(source, src.fd_tag);
    if (revents & (glib::ffi::G_IO_IN | glib::ffi::G_IO_ERR | glib::ffi::G_IO_HUP)) != 0 {
        src.empty_dispatches = 0;
        return glib::ffi::GTRUE;
    }
    let Some(inner_rc) = src.inner.upgrade() else {
        return glib::ffi::GTRUE;
    };
    let Ok(inner) = inner_rc.try_borrow() else {
        return glib::ffi::GFALSE;
    };
    if inner.locked_pointer.is_none() || inner.unavailable {
        return glib::ffi::GTRUE;
    }
    if inner.has_pending_events() && src.empty_dispatches < MAX_CONSECUTIVE_EMPTY_PREPARES {
        return glib::ffi::GTRUE;
    }
    glib::ffi::GFALSE
}

unsafe extern "C" fn wl_source_dispatch(
    source: *mut glib::ffi::GSource,
    _callback: glib::ffi::GSourceFunc,
    _user_data: glib::ffi::gpointer,
) -> glib::ffi::gboolean {
    let src = &mut *(source as *mut WaylandDispatchSource);
    let Some(inner_rc) = src.inner.upgrade() else {
        return glib::ffi::G_SOURCE_REMOVE;
    };
    let Ok(mut inner) = inner_rc.try_borrow_mut() else {
        return glib::ffi::G_SOURCE_CONTINUE;
    };
    if inner.locked_pointer.is_none() || inner.unavailable {
        inner.poll_source = None;
        return glib::ffi::G_SOURCE_REMOVE;
    }
    let revents = glib::ffi::g_source_query_unix_fd(source, src.fd_tag);
    if (revents & (glib::ffi::G_IO_ERR | glib::ffi::G_IO_HUP)) != 0 {
        warn!("Wayland display fd reported ERR/HUP; disabling native pointer lock");
        inner.unavailable = true;
        inner.poll_source = None;
        return glib::ffi::G_SOURCE_REMOVE;
    }
    match inner.dispatch_pending() {
        Ok(0) => {
            src.empty_dispatches = src.empty_dispatches.saturating_add(1);
            glib::ffi::G_SOURCE_CONTINUE
        }
        Ok(_) => {
            src.empty_dispatches = 0;
            glib::ffi::G_SOURCE_CONTINUE
        }
        Err(()) => {
            inner.poll_source = None;
            glib::ffi::G_SOURCE_REMOVE
        }
    }
}

unsafe extern "C" fn wl_source_finalize(source: *mut glib::ffi::GSource) {
    let src = source as *mut WaylandDispatchSource;
    std::ptr::drop_in_place(&mut (*src).inner);
}

fn attach_wayland_dispatch_source(
    wl_fd: std::os::fd::RawFd,
    inner_weak: Weak<RefCell<WaylandPointerLockInner>>,
) -> Option<glib::SourceId> {
    unsafe {
        let raw = glib::ffi::g_source_new(
            WAYLAND_SOURCE_FUNCS.0.get(),
            std::mem::size_of::<WaylandDispatchSource>() as u32,
        );
        if raw.is_null() {
            return None;
        }
        let src = raw as *mut WaylandDispatchSource;
        std::ptr::write(&mut (*src).inner, inner_weak);
        (*src).empty_dispatches = 0;
        (*src).fd_tag = glib::ffi::g_source_add_unix_fd(
            raw,
            wl_fd,
            glib::ffi::G_IO_IN | glib::ffi::G_IO_ERR | glib::ffi::G_IO_HUP,
        );
        // Priority 1 runs right after GdkWaylandEventSource (0) reads wl_fd and strictly
        // before GDK_PRIORITY_REDRAW (120), avoiding frame-clock stalls.
        glib::ffi::g_source_set_priority(raw, WAYLAND_SOURCE_PRIORITY);
        glib::ffi::g_source_set_name(raw, c"qp-wayland-pointer".as_ptr());
        let id = glib::ffi::g_source_attach(raw, std::ptr::null_mut());
        glib::ffi::g_source_unref(raw);
        if id == 0 {
            None
        } else {
            Some(glib::SourceId::from_glib(id))
        }
    }
}

impl Drop for WaylandPointerLockInner {
    fn drop(&mut self) {
        self.release_active_lock();
        if let Some(c) = self.state.constraints.take() {
            c.destroy();
        }
        if let Some(m) = self.state.rel_manager.take() {
            m.destroy();
        }
        drop(self.registry.take());
        if let Some(ref conn) = self.conn {
            if let Err(err) = conn.flush() {
                debug!(?err, "failed to flush Wayland connection during pointer lock teardown");
            }
        }
    }
}

/// Safe GTK4-integrated wrapper around Wayland pointer locking and unaccelerated relative motion.
#[derive(Clone)]
pub struct WaylandPointerLock {
    inner: Rc<RefCell<WaylandPointerLockInner>>,
}

impl Default for WaylandPointerLock {
    fn default() -> Self {
        Self::new()
    }
}

impl WaylandPointerLock {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(RefCell::new(WaylandPointerLockInner::new())),
        }
    }

    /// Requests a persistent pointer lock on `surface` for `seat` and forwards hardware relative
    /// motion directly into `input_handle`. Returns `false` if neither direct `evdev` nor Wayland
    /// pointer lock is available.
    #[allow(dead_code)]
    pub fn lock(
        &self,
        surface: &gdk4::Surface,
        seat: &gdk4::Seat,
        input_handle: InputHandle,
    ) -> bool {
        self.lock_with_tuning(surface, seat, input_handle, true, None)
    }

    /// Like [`Self::lock`], with explicit control over direct `evdev` grab eligibility and
    /// optional thread-tuning hook for the `qp-evdev-mouse` reader thread.
    pub fn lock_with_tuning(
        &self,
        surface: &gdk4::Surface,
        seat: &gdk4::Seat,
        input_handle: InputHandle,
        allow_evdev: bool,
        on_evdev_thread_start: Option<Box<dyn FnOnce() + Send>>,
    ) -> bool {
        self.inner.borrow_mut().release_active_lock();

        // Try direct Linux evdev grab first when foreground-active so high-polling mice
        // (1000-8000 Hz) bypass kwin_wayland and GTK4 main-loop wakeups during aim-lock.
        // A rapid re-lock uses Wayland until the next lock cycle. Never grab a
        // partially released set of receiver interfaces or join a live reader here.
        let evdev_grab = if allow_evdev && self.inner.borrow_mut().state.can_grab_evdev() {
            EvdevMouseGrab::try_acquire(input_handle.clone(), on_evdev_thread_start)
        } else {
            None
        };

        let wayland_handles = surface
            .downcast_ref::<WaylandSurface>()
            .zip(seat.downcast_ref::<WaylandSeat>())
            .filter(|_| seat.pointer().is_some())
            .and_then(|(ws, wseat)| ws.wl_surface().zip(wseat.wl_seat()));

        let Some((wl_surface, wl_seat)) = wayland_handles else {
            if let Some(grab) = evdev_grab {
                let mut inner = self.inner.borrow_mut();
                inner.state.input_handle = Some(input_handle);
                inner.state.evdev_grab = Some(grab);
                return true;
            }
            return false;
        };
        let display = surface.display();

        let started_wayland = {
            let mut inner = self.inner.borrow_mut();
            if !inner.ensure_initialized(&display) {
                if let Some(grab) = evdev_grab {
                    inner.state.input_handle = Some(input_handle);
                    inner.state.evdev_grab = Some(grab);
                    return true;
                }
                return false;
            }
            let (Some(conn), Some(queue), Some(constraints), Some(rel_manager)) = (
                inner.conn.clone(),
                inner.queue.as_ref(),
                inner.state.constraints.as_ref(),
                inner.state.rel_manager.as_ref(),
            ) else {
                if let Some(grab) = evdev_grab {
                    inner.state.input_handle = Some(input_handle);
                    inner.state.evdev_grab = Some(grab);
                    return true;
                }
                return false;
            };
            let qh = queue.handle();
            let wl_pointer = wl_seat.get_pointer(&qh, ());
            let locked_pointer = constraints.lock_pointer(
                &wl_surface,
                &wl_pointer,
                None,
                Lifetime::Persistent,
                &qh,
                (),
            );
            // Skip Wayland relative_pointer while direct evdev grab owns raw mouse deltas;
            // zwp_locked_pointer_v1 still traps stray touchpad motion and signals compositor unlock.
            let relative_pointer = if evdev_grab.is_none() {
                Some(rel_manager.get_relative_pointer(&wl_pointer, &qh, ()))
            } else {
                None
            };
            let flush_res = conn.flush();
            inner.state.input_handle = Some(input_handle);
            inner.state.evdev_grab = evdev_grab;
            inner.state.compositor_locked = false;
            inner.state.lock_pending = true;
            inner.state.received_rel_motion = false;
            inner.wl_pointer = Some(wl_pointer);
            inner.locked_pointer = Some(locked_pointer);
            inner.relative_pointer = relative_pointer;
            if let Err(err) = flush_res {
                warn!(?err, "failed to flush Wayland pointer lock request");
                inner.release_active_lock();
                return false;
            }
            true
        };

        let wl_fd = if started_wayland {
            self.inner
                .borrow()
                .conn
                .as_ref()
                .map(|c| c.as_fd().as_raw_fd())
                .unwrap_or(-1)
        } else {
            -1
        };

        if started_wayland {
            let inner_weak = Rc::downgrade(&self.inner);
            let source_id = if wl_fd >= 0 {
                attach_wayland_dispatch_source(wl_fd, inner_weak.clone())
            } else {
                None
            }
            .unwrap_or_else(|| {
                glib::timeout_add_local_full(
                    Duration::from_millis(2),
                    glib::Priority::DEFAULT,
                    move || {
                        let Some(inner_rc) = inner_weak.upgrade() else {
                            return glib::ControlFlow::Break;
                        };
                        if let Ok(mut inner) = inner_rc.try_borrow_mut() {
                            if inner.locked_pointer.is_none() || inner.unavailable {
                                inner.poll_source = None;
                                return glib::ControlFlow::Break;
                            }
                            if inner.dispatch_pending().is_err() {
                                inner.poll_source = None;
                                return glib::ControlFlow::Break;
                            }
                        }
                        glib::ControlFlow::Continue
                    },
                )
            });
            self.inner.borrow_mut().poll_source = Some(source_id);
        }

        started_wayland
    }

    /// Destroys active lock/relative-pointer objects and releases our auxiliary `wl_pointer`.
    pub fn unlock(&self) {
        self.inner.borrow_mut().release_active_lock();
    }

    /// Drains any pending Wayland events already read onto our queue by GTK4.
    pub fn dispatch_pending(&self) {
        if let Ok(mut inner) = self.inner.try_borrow_mut() {
            if inner.locked_pointer.is_some() && !inner.unavailable {
                let _ = inner.dispatch_pending();
            } else {
                inner.check_evdev_liveness();
            }
        }
    }

    /// Returns `true` when direct `evdev` mouse grab is actively streaming raw events.
    #[allow(dead_code)]
    pub fn is_evdev_active(&self) -> bool {
        self.inner
            .try_borrow()
            .map(|i| i.state.evdev_grab.as_ref().is_some_and(EvdevMouseGrab::is_alive))
            .unwrap_or(false)
    }

    /// Returns `true` when direct `evdev` or the compositor is delivering relative motion during the active lock.
    pub fn is_receiving_relative_motion(&self) -> bool {
        self.inner
            .try_borrow()
            .map(|i| {
                i.state.evdev_grab.as_ref().is_some_and(EvdevMouseGrab::is_alive)
                    || (i.state.compositor_locked && i.state.received_rel_motion)
            })
            .unwrap_or(false)
    }

    /// Returns `true` when direct `evdev` grab or native Wayland pointer lock is active (suppresses cursor-delta fallback).
    pub fn is_wayland_lock_active(&self) -> bool {
        self.inner
            .try_borrow()
            .map(|i| {
                i.state.evdev_grab.as_ref().is_some_and(EvdevMouseGrab::is_alive)
                    || (i.locked_pointer.is_some()
                        && !i.unavailable
                        && (i.state.compositor_locked || i.state.lock_pending))
            })
            .unwrap_or(false)
    }

    /// Returns `true` when a lock request (direct `evdev` or Wayland) is currently held.
    pub fn has_lock_request(&self) -> bool {
        self.inner
            .try_borrow()
            .map(|i| {
                i.state.evdev_grab.as_ref().is_some_and(EvdevMouseGrab::is_alive)
                    || i.locked_pointer.is_some()
            })
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk4::prelude::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use wayland_client::protocol::wl_callback::{self, WlCallback};

    impl Dispatch<WlCallback, Arc<AtomicBool>> for DispatchState {
        fn event(
            _state: &mut Self,
            _proxy: &WlCallback,
            event: wl_callback::Event,
            done: &Arc<AtomicBool>,
            _conn: &Connection,
            _qh: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_callback::Event::Done { .. }) {
                done.store(true, Ordering::SeqCst);
            }
        }
    }

    #[test]
    #[ignore = "requires private headless Wayland compositor socket (WAYLAND_DISPLAY=qp-headless)"]
    fn wayland_dispatch_source_drains_buffered_events_without_spin() {
        gtk4::init().expect("gtk4 init on headless Wayland");
        let win = gtk4::Window::new();
        win.set_default_size(640, 480);
        win.present();

        let ctx = glib::MainContext::default();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while win.native().and_then(|n| n.surface()).is_none()
            && std::time::Instant::now() < deadline
        {
            ctx.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }

        let gdk_surface = win
            .native()
            .and_then(|n| n.surface())
            .expect("realized Wayland surface");
        let seat = gdk_surface.display().default_seat().expect("default seat");

        // Build a minimal InputHandle backed by a dummy scheme and no-op sink.
        struct NoopSink;
        impl qp_input::sink::InputSink for NoopSink {
            fn send(&mut self, _event: qp_input::sink::GuestInputEvent) -> Result<(), qp_input::InputError> {
                Ok(())
            }
        }
        let scheme = qp_core::keymap::empty_passthrough_scheme_file("test");
        let cfg = qp_input::worker::InputRuntimeConfig::new(
            qp_core::models::InstanceId::new("wllock").expect("id"),
            scheme,
            qp_input::sink::ViewportGeometry::new(1920, 1440),
        );
        let rt = qp_input::worker::InputRuntime::spawn(cfg, NoopSink).expect("runtime");

        let lock = WaylandPointerLock::new();
        assert!(lock.lock(&gdk_surface, &seat, rt.handle()), "Wayland lock setup failed");
        assert!(lock.is_wayland_lock_active());

        // Inject a wl_display.sync() on our auxiliary queue and read its reply off wl_fd
        // WITHOUT dispatching our queue — simulating GdkWaylandEventSource / eglSwapBuffers
        // emptying wl_fd while leaving events buffered inside libwayland.
        let sync_done = Arc::new(AtomicBool::new(false));
        let (conn, _cb) = {
            let inner = lock.inner.borrow();
            let conn = inner.conn.clone().expect("conn");
            let qh = inner.queue.as_ref().expect("queue").handle();
            let cb = conn.display().sync(&qh, Arc::clone(&sync_done));
            conn.flush().expect("flush sync");
            (conn, cb)
        };
        let t_wait = std::time::Instant::now() + Duration::from_secs(2);
        while !lock.inner.borrow().has_pending_events() && std::time::Instant::now() < t_wait {
            if let Some(guard) = conn.prepare_read() {
                let _ = guard.read_without_dispatch();
            }
            if lock.inner.borrow().has_pending_events() {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(
            lock.inner.borrow().has_pending_events(),
            "expected buffered Wayland reply pending before GLib dispatch"
        );

        // Pump GLib main loop (no timeout wait, no new socket bytes): qp-wayland-pointer MUST wake
        // on prepare_read() == None and dispatch sync_done immediately.
        for _ in 0..8 {
            ctx.iteration(false);
            if sync_done.load(Ordering::SeqCst) {
                break;
            }
        }
        assert!(
            sync_done.load(Ordering::SeqCst),
            "custom GSource failed to dispatch already-buffered Wayland event with empty wl_fd"
        );

        // Verify zero busy-spin while idle (measure non-blocking iterations over 100ms).
        let t_spin = std::time::Instant::now();
        let mut fired = 0u32;
        while t_spin.elapsed() < Duration::from_millis(100) {
            if ctx.iteration(false) {
                fired += 1;
            } else {
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        assert!(
            fired < 20,
            "custom GSource busy-spun while idle: {fired} dispatches in 100ms"
        );

        lock.unlock();
        assert!(!lock.has_lock_request());
        win.close();
        rt.shutdown();
    }
}
