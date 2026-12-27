//! X11 / XWayland interactive resize synchronization.
//!
//! `winit` 0.30 on X11 creates windows with `ForgetGravity` (discarding the
//! backing pixmap to black on every `ConfigureWindow`) and without EWMH
//! `_NET_WM_SYNC_REQUEST` / `_NET_WM_SYNC_REQUEST_COUNTER`, while Slint's X11
//! `TimerBasedFrameThrottle` defers resize redraws by a 6–16 ms timer tick.
//!
//! Furthermore, under XWayland + Mesa DRI3 with `vblank_mode=0`, acknowledging
//! basic `_NET_WM_SYNC_REQUEST` faster than the display refresh rate lets
//! Mutter advance the window's `(x, y)` position while XWayland is still
//! holding the newer `PresentPixmap` behind the previous frame's
//! `wl_surface.frame` callback — causing a 1-step (`±2–3 px`) right-edge
//! vibration when dragging the left edge.
//!
//! `X11ResizeSync` solves all of these layers cleanly on X11/XWayland while
//! preserving X11 window activation (`_NET_ACTIVE_WINDOW`), centering, and
//! non-blocking `vblank_mode=0`:
//! 1. Sets `NorthWestGravity` on every SDM X11 window so XWayland preserves
//!    existing top-left pixels across backing-pixmap reallocations.
//! 2. Advertises EWMH Extended Frame Sync (`[basic_counter, extended_counter]`
//!    in `_NET_WM_SYNC_REQUEST_COUNTER`) whenever `_NET_SUPPORTED` lists
//!    `_NET_WM_FRAME_DRAWN` (GNOME Mutter, etc.), falling back to 1-counter
//!    Basic sync otherwise.
//! 3. Brackets resize draws with `odd -> even` transitions on the extended
//!    counter and paces consecutive resize steps against Mutter's
//!    `_NET_WM_FRAME_DRAWN` completion event (with a 22 ms safety cap) so each
//!    vblank composites an atomically matched `(x, y)` + `width × height`
//!    OpenGL buffer with zero black flashes and zero edge vibration.

use slint::winit_030::{
    CustomApplicationHandler, EventResult, WinitWindowAccessor,
    winit::{
        event::{StartCause, WindowEvent},
        event_loop::{ActiveEventLoop, ControlFlow},
        raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle},
        window::{Window, WindowId},
    },
};
use std::collections::HashMap;
use std::ffi::{c_int, c_uchar, c_uint, c_ulong};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use x11_dl::sync::{XSyncCounter, XSyncValue, Xext};
use x11_dl::xlib::{
    self, AnyPropertyType, Atom, Bool, CWBitGravity, ClientMessage, ConfigureNotify, Display,
    Expose, NorthWestGravity, PropModeReplace, Window as XWindow, XClientMessageEvent,
    XConfigureEvent, XEvent, XExposeEvent, XSetWindowAttributes, Xlib, xEvent,
};

/// Fail-safe deadline if a non-compliant WM ever sends `_NET_WM_SYNC_REQUEST`
/// without a following `ConfigureNotify` (well below Mutter's 200 ms timeout).
const STAGED_SYNC_TIMEOUT: Duration = Duration::from_millis(40);

/// Maximum time to wait for `_NET_WM_FRAME_DRAWN` before releasing a deferred
/// resize redraw (covers 60 Hz–144 Hz vblanks while never stalling an
/// occluded/minimized window).
const FRAME_DRAWN_TIMEOUT: Duration = Duration::from_millis(22);

type WireToEventFn = unsafe extern "C" fn(*mut Display, *mut XEvent, *mut xEvent) -> Bool;

static HOOKED_DISPLAY: AtomicUsize = AtomicUsize::new(0);
static WM_PROTOCOLS_ATOM: AtomicU64 = AtomicU64::new(0);
static NET_WM_SYNC_REQUEST_ATOM: AtomicU64 = AtomicU64::new(0);
static NET_WM_FRAME_DRAWN_ATOM: AtomicU64 = AtomicU64::new(0);
static PREV_CLIENT_MESSAGE_WIRE: AtomicUsize = AtomicUsize::new(0);
static PREV_CONFIGURE_NOTIFY_WIRE: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SyncRequest {
    serial: i64,
    extended: bool,
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct WireWindowSync {
    /// Request received in `_NET_WM_SYNC_REQUEST`, awaiting its paired `ConfigureNotify`.
    staged: Option<(SyncRequest, Instant)>,
    /// Request promoted once its paired `ConfigureNotify` arrived off the wire.
    ready: Option<SyncRequest>,
    /// Highest extended counter value acknowledged by Mutter via `_NET_WM_FRAME_DRAWN`.
    last_frame_drawn: i64,
}

impl WireWindowSync {
    fn on_sync_request(&mut self, req: SyncRequest, now: Instant) {
        if req.serial <= 0 {
            return;
        }
        match self.staged {
            Some((cur, _)) if cur.extended == req.extended && cur.serial >= req.serial => {}
            _ => self.staged = Some((req, now)),
        }
    }

    fn on_configure_notify(&mut self) {
        if let Some((req, _)) = self.staged.take() {
            self.ready = Some(match self.ready {
                Some(cur) if cur.extended == req.extended => SyncRequest {
                    serial: cur.serial.max(req.serial),
                    extended: req.extended,
                },
                _ => req,
            });
        }
    }

    fn on_frame_drawn(&mut self, serial: i64) {
        if serial > self.last_frame_drawn {
            self.last_frame_drawn = serial;
        }
    }

    fn take_ready(&mut self) -> Option<SyncRequest> {
        self.ready.take()
    }

    fn promote_expired_staged(&mut self, now: Instant) -> Option<Duration> {
        let (req, at) = self.staged?;
        let elapsed = now.saturating_duration_since(at);
        if elapsed >= STAGED_SYNC_TIMEOUT {
            self.staged = None;
            self.ready = Some(match self.ready {
                Some(cur) if cur.extended == req.extended => SyncRequest {
                    serial: cur.serial.max(req.serial),
                    extended: req.extended,
                },
                _ => req,
            });
            None
        } else {
            Some(STAGED_SYNC_TIMEOUT - elapsed)
        }
    }
}

fn wire_map() -> &'static Mutex<HashMap<XWindow, WireWindowSync>> {
    static MAP: OnceLock<Mutex<HashMap<XWindow, WireWindowSync>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Clone, Copy)]
struct PreRegisteredWindow {
    xwindow: XWindow,
    basic_counter: Option<XSyncCounter>,
    extended_counter: Option<XSyncCounter>,
}

/// Windows whose X11 sync properties were installed in `RenderingSetup`
/// strictly *before* `winit` called `XMapWindow` (required by GNOME Mutter,
/// which only reads `_NET_WM_SYNC_REQUEST_COUNTER` at initial window manage).
fn pre_registered() -> &'static Mutex<HashMap<WindowId, PreRegisteredWindow>> {
    static MAP: OnceLock<Mutex<HashMap<WindowId, PreRegisteredWindow>>> = OnceLock::new();
    MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn debug_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("SDM_X11_SYNC_DEBUG").is_ok_and(|v| v != "0" && !v.is_empty()))
}

#[inline]
pub(crate) fn pack_sync_serial(lo: u32, hi: i32) -> i64 {
    ((hi as i64) << 32) | (lo as u64 as i64)
}

#[inline]
pub(crate) fn unpack_sync_serial(serial: i64) -> XSyncValue {
    XSyncValue {
        hi: (serial >> 32) as c_int,
        lo: (serial & 0xffff_ffff) as c_uint,
    }
}

/// Compute the next strictly increasing **even** extended counter target `>= requested`
/// so `target - 1` (odd) cleanly brackets frame start and `target` (even) cleanly
/// acknowledges the WM's `_NET_WM_SYNC_REQUEST` and triggers `_NET_WM_FRAME_DRAWN`.
#[inline]
pub(crate) fn next_extended_even(current_even: i64, requested: i64) -> i64 {
    let base_even = current_even + (current_even & 1);
    let min_next = base_even.saturating_add(2);
    let req_even = if requested > 0 { requested.saturating_add(requested & 1) } else { 0 };
    min_next.max(req_even)
}

/// Note: Xlib holds `LockDisplay(dpy)` inside `wire_to_event`, so these hooks
/// must never call back into Xlib functions on `dpy`.
unsafe extern "C" fn on_client_message_wire(
    dpy: *mut Display,
    re: *mut XEvent,
    wire: *mut xEvent,
) -> Bool {
    let prev_ptr = PREV_CLIENT_MESSAGE_WIRE.load(Ordering::Acquire);
    if prev_ptr == 0 {
        return 0;
    }
    let prev: WireToEventFn = unsafe { std::mem::transmute(prev_ptr) };
    let status = unsafe { prev(dpy, re, wire) };
    if status != 0 && !re.is_null() {
        let cm: &XClientMessageEvent = unsafe { (*re).as_ref() };
        if cm.format == 32 {
            let wm_protocols = WM_PROTOCOLS_ATOM.load(Ordering::Relaxed) as Atom;
            let sync_req = NET_WM_SYNC_REQUEST_ATOM.load(Ordering::Relaxed) as Atom;
            let frame_drawn = NET_WM_FRAME_DRAWN_ATOM.load(Ordering::Relaxed) as Atom;

            if wm_protocols != 0
                && sync_req != 0
                && cm.message_type == wm_protocols
                && (cm.data.get_long(0) as Atom) == sync_req
            {
                let lo = cm.data.get_long(2) as u32;
                let hi = cm.data.get_long(3) as i32;
                let extended = cm.data.get_long(4) != 0;
                let serial = pack_sync_serial(lo, hi);
                if serial > 0
                    && let Ok(mut map) = wire_map().lock()
                {
                    if debug_enabled() {
                        eprintln!(
                            "[x11_sync] recv _NET_WM_SYNC_REQUEST win=0x{:x} serial={} extended={}",
                            cm.window, serial, extended
                        );
                    }
                    map.entry(cm.window)
                        .or_default()
                        .on_sync_request(SyncRequest { serial, extended }, Instant::now());
                }
            } else if frame_drawn != 0 && cm.message_type == frame_drawn {
                let lo = cm.data.get_long(0) as u32;
                let hi = cm.data.get_long(1) as i32;
                let serial = pack_sync_serial(lo, hi);
                if debug_enabled() {
                    eprintln!(
                        "[x11_sync] recv _NET_WM_FRAME_DRAWN win=0x{:x} serial={}",
                        cm.window, serial
                    );
                }
                if serial > 0
                    && let Ok(mut map) = wire_map().lock()
                {
                    map.entry(cm.window).or_default().on_frame_drawn(serial);
                }
            }
        }
    }
    status
}

unsafe extern "C" fn on_configure_notify_wire(
    dpy: *mut Display,
    re: *mut XEvent,
    wire: *mut xEvent,
) -> Bool {
    let prev_ptr = PREV_CONFIGURE_NOTIFY_WIRE.load(Ordering::Acquire);
    if prev_ptr == 0 {
        return 0;
    }
    let prev: WireToEventFn = unsafe { std::mem::transmute(prev_ptr) };
    let status = unsafe { prev(dpy, re, wire) };
    if status != 0 && !re.is_null() {
        let ce: &XConfigureEvent = unsafe { (*re).as_ref() };
        if ce.event == ce.window
            && let Ok(mut map) = wire_map().lock()
            && let Some(entry) = map.get_mut(&ce.window)
        {
            entry.on_configure_notify();
        }
    }
    status
}

/// Check whether the active EWMH window manager advertises `target_atom` in
/// `_NET_SUPPORTED` on the root window.
unsafe fn wm_supports_atom(xlib: &Xlib, dpy: *mut Display, target_atom: Atom) -> bool {
    if target_atom == 0 {
        return false;
    }
    let net_supported = unsafe { (xlib.XInternAtom)(dpy, c"_NET_SUPPORTED".as_ptr(), xlib::True) };
    if net_supported == 0 {
        return false;
    }
    let screen = unsafe { (xlib.XDefaultScreen)(dpy) };
    let root = unsafe { (xlib.XRootWindow)(dpy, screen) };
    let mut actual_type: Atom = 0;
    let mut actual_format: c_int = 0;
    let mut nitems: c_ulong = 0;
    let mut bytes_after: c_ulong = 0;
    let mut prop: *mut c_uchar = std::ptr::null_mut();
    let ok = unsafe {
        (xlib.XGetWindowProperty)(
            dpy,
            root,
            net_supported,
            0,
            2048,
            xlib::False,
            AnyPropertyType as Atom,
            &mut actual_type,
            &mut actual_format,
            &mut nitems,
            &mut bytes_after,
            &mut prop,
        )
    };
    if ok != 0 || prop.is_null() {
        return false;
    }
    let found = if actual_format == 32 && nitems > 0 {
        // Xlib format=32 returns an array of `c_ulong` (`Atom`) values.
        let atoms = unsafe { std::slice::from_raw_parts(prop.cast::<Atom>(), nitems as usize) };
        atoms.contains(&target_atom)
    } else {
        false
    };
    unsafe {
        (xlib.XFree)(prop.cast());
    }
    found
}

struct X11Api {
    xlib: Xlib,
    xext: Option<Xext>,
    dpy: *mut Display,
    net_wm_sync_request: Atom,
    net_wm_sync_request_counter: Atom,
    cardinal: Atom,
    supports_frame_drawn: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingDrawAck {
    Basic(i64),
    Extended(i64),
}

struct TrackedWindow {
    xwindow: XWindow,
    basic_counter: Option<XSyncCounter>,
    extended_counter: Option<XSyncCounter>,
    /// Sync acknowledgment snapshotted right before `Slint::draw()` runs in `RedrawRequested`.
    drawn_sync: Option<PendingDrawAck>,
    last_basic_acked: i64,
    last_ext_acked: i64,
    /// Last extended frame value awaiting Mutter's `_NET_WM_FRAME_DRAWN` completion.
    in_flight_drawn: Option<(i64, Instant)>,
    /// True when a `WindowEvent::Resized` arrived mid-vblank and was held until `_NET_WM_FRAME_DRAWN`.
    deferred_resize_redraw: bool,
}

impl TrackedWindow {
    fn refresh_in_flight(&mut self, last_frame_drawn: i64, now: Instant) -> Option<Duration> {
        let (expected, sent_at) = self.in_flight_drawn?;
        if last_frame_drawn >= expected {
            self.in_flight_drawn = None;
            return None;
        }
        let elapsed = now.saturating_duration_since(sent_at);
        if elapsed >= FRAME_DRAWN_TIMEOUT {
            self.in_flight_drawn = None;
            None
        } else {
            Some(FRAME_DRAWN_TIMEOUT - elapsed)
        }
    }
}

pub struct X11ResizeSync {
    api: Option<X11Api>,
    init_attempted: bool,
    windows: HashMap<WindowId, TrackedWindow>,
}

impl Default for X11ResizeSync {
    fn default() -> Self {
        Self::new()
    }
}

impl X11Api {
    fn open_for_display(dpy: *mut Display) -> Option<Self> {
        if dpy.is_null() {
            return None;
        }
        let xlib = Xlib::open().ok()?;
        unsafe {
            let wm_protocols = (xlib.XInternAtom)(dpy, c"WM_PROTOCOLS".as_ptr(), xlib::False);
            let net_wm_sync_request =
                (xlib.XInternAtom)(dpy, c"_NET_WM_SYNC_REQUEST".as_ptr(), xlib::False);
            let net_wm_sync_request_counter =
                (xlib.XInternAtom)(dpy, c"_NET_WM_SYNC_REQUEST_COUNTER".as_ptr(), xlib::False);
            let net_wm_frame_drawn =
                (xlib.XInternAtom)(dpy, c"_NET_WM_FRAME_DRAWN".as_ptr(), xlib::False);
            let cardinal = (xlib.XInternAtom)(dpy, c"CARDINAL".as_ptr(), xlib::False);
            let supports_frame_drawn = wm_supports_atom(&xlib, dpy, net_wm_frame_drawn);

            let xext = Xext::open().ok().and_then(|ext| {
                let (mut ev_base, mut err_base) = (0, 0);
                if (ext.XSyncQueryExtension)(dpy, &mut ev_base, &mut err_base) == 0 {
                    return None;
                }
                let (mut major, mut minor) = (3, 0);
                if (ext.XSyncInitialize)(dpy, &mut major, &mut minor) == 0 || major < 3 {
                    return None;
                }
                Some(ext)
            });

            if xext.is_some()
                && wm_protocols != 0
                && net_wm_sync_request != 0
                && net_wm_sync_request_counter != 0
                && HOOKED_DISPLAY
                    .compare_exchange(0, dpy as usize, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                WM_PROTOCOLS_ATOM.store(wm_protocols as u64, Ordering::Relaxed);
                NET_WM_SYNC_REQUEST_ATOM.store(net_wm_sync_request as u64, Ordering::Relaxed);
                NET_WM_FRAME_DRAWN_ATOM.store(net_wm_frame_drawn as u64, Ordering::Relaxed);

                if let Some(prev_cm) =
                    (xlib.XESetWireToEvent)(dpy, ClientMessage, Some(on_client_message_wire))
                    && prev_cm as usize != on_client_message_wire as *const () as usize
                {
                    PREV_CLIENT_MESSAGE_WIRE.store(prev_cm as usize, Ordering::Release);
                }
                if let Some(prev_cfg) =
                    (xlib.XESetWireToEvent)(dpy, ConfigureNotify, Some(on_configure_notify_wire))
                    && prev_cfg as usize != on_configure_notify_wire as *const () as usize
                {
                    PREV_CONFIGURE_NOTIFY_WIRE.store(prev_cfg as usize, Ordering::Release);
                }
            }

            Some(X11Api {
                xlib,
                xext,
                dpy,
                net_wm_sync_request,
                net_wm_sync_request_counter,
                cardinal,
                supports_frame_drawn,
            })
        }
    }

    fn setup_window(&self, xwindow: XWindow) -> (Option<XSyncCounter>, Option<XSyncCounter>) {
        let mut basic_counter = None;
        let mut extended_counter = None;
        unsafe {
            // Preserve existing top-left pixels across XWayland backing-pixmap resizes
            // instead of clearing the surface to black (`ForgetGravity`).
            let mut attrs: XSetWindowAttributes = std::mem::zeroed();
            attrs.bit_gravity = NorthWestGravity;
            (self.xlib.XChangeWindowAttributes)(self.dpy, xwindow, CWBitGravity, &mut attrs);

            if let Some(ext) = self.xext.as_ref()
                && PREV_CLIENT_MESSAGE_WIRE.load(Ordering::Acquire) != 0
                && PREV_CONFIGURE_NOTIFY_WIRE.load(Ordering::Acquire) != 0
            {
                let c_basic = (ext.XSyncCreateCounter)(self.dpy, XSyncValue { hi: 0, lo: 0 });
                let c_ext = if self.supports_frame_drawn {
                    (ext.XSyncCreateCounter)(self.dpy, XSyncValue { hi: 0, lo: 0 })
                } else {
                    0
                };
                if c_basic != 0 {
                    // Xlib format=32 requires `c_ulong` elements on 64-bit platforms.
                    if c_ext != 0 {
                        let counters: [c_ulong; 2] = [c_basic, c_ext];
                        (self.xlib.XChangeProperty)(
                            self.dpy,
                            xwindow,
                            self.net_wm_sync_request_counter,
                            self.cardinal,
                            32,
                            PropModeReplace,
                            counters.as_ptr().cast::<c_uchar>(),
                            2,
                        );
                        extended_counter = Some(c_ext);
                    } else {
                        let counter_prop: c_ulong = c_basic;
                        (self.xlib.XChangeProperty)(
                            self.dpy,
                            xwindow,
                            self.net_wm_sync_request_counter,
                            self.cardinal,
                            32,
                            PropModeReplace,
                            (&raw const counter_prop).cast::<c_uchar>(),
                            1,
                        );
                    }

                    // Append `_NET_WM_SYNC_REQUEST` without clobbering winit's
                    // `WM_DELETE_WINDOW` and `_NET_WM_PING` protocols.
                    let mut existing_ptr: *mut Atom = std::ptr::null_mut();
                    let mut count: c_int = 0;
                    let mut protocols = Vec::with_capacity(4);
                    if (self.xlib.XGetWMProtocols)(self.dpy, xwindow, &mut existing_ptr, &mut count)
                        != 0
                        && !existing_ptr.is_null()
                    {
                        if count > 0 {
                            protocols.extend_from_slice(std::slice::from_raw_parts(
                                existing_ptr,
                                count as usize,
                            ));
                        }
                        (self.xlib.XFree)(existing_ptr.cast());
                    }
                    if !protocols.contains(&self.net_wm_sync_request) {
                        protocols.push(self.net_wm_sync_request);
                        (self.xlib.XSetWMProtocols)(
                            self.dpy,
                            xwindow,
                            protocols.as_mut_ptr(),
                            protocols.len() as c_int,
                        );
                    }
                    basic_counter = Some(c_basic);
                }
            }
            (self.xlib.XFlush)(self.dpy);
        }
        if debug_enabled() {
            eprintln!(
                "[x11_sync] setup win=0x{:x} basic={:?} ext={:?} supports_frame_drawn={}",
                xwindow, basic_counter, extended_counter, self.supports_frame_drawn
            );
        }
        (basic_counter, extended_counter)
    }
}

/// Register X11 `NorthWestGravity`, `_NET_WM_SYNC_REQUEST_COUNTER`, and
/// `WM_PROTOCOLS` on `win` during Slint's pre-map `RenderingSetup` pass —
/// strictly before `winit` calls `XMapWindow` so GNOME Mutter sees the
/// counters at initial window manage time.
pub fn install_pre_map_sync<C: slint::ComponentHandle + 'static>(handle: &C) {
    let weak = handle.as_weak();
    let _ = handle.window().set_rendering_notifier(move |state, _| {
        if !matches!(state, slint::RenderingState::RenderingSetup) {
            return;
        }
        let Some(comp) = weak.upgrade() else { return };
        comp.window().with_winit_window(|win| {
            let wid = win.id();
            if pre_registered().lock().is_ok_and(|m| m.contains_key(&wid)) {
                return;
            }
            let dpy = match win.display_handle().ok().map(|h| h.as_raw()) {
                Some(RawDisplayHandle::Xlib(dh)) => dh.display.map(|p| p.as_ptr() as *mut Display),
                _ => None,
            };
            let xwindow = match win.window_handle().ok().map(|h| h.as_raw()) {
                Some(RawWindowHandle::Xlib(wh)) if wh.window != 0 => Some(wh.window as XWindow),
                _ => None,
            };
            let (Some(dpy), Some(xwindow)) = (dpy, xwindow) else { return };
            let Some(api) = X11Api::open_for_display(dpy) else { return };
            let (basic_counter, extended_counter) = api.setup_window(xwindow);
            if let Ok(mut map) = pre_registered().lock() {
                map.insert(wid, PreRegisteredWindow { xwindow, basic_counter, extended_counter });
            }
        });
    });
}

impl X11ResizeSync {
    pub fn new() -> Self {
        Self {
            api: None,
            init_attempted: false,
            windows: HashMap::new(),
        }
    }

    fn ensure_api(&mut self, event_loop: &ActiveEventLoop) -> Option<&X11Api> {
        if self.init_attempted {
            return self.api.as_ref();
        }
        self.init_attempted = true;

        let raw_display = event_loop.display_handle().ok()?.as_raw();
        let RawDisplayHandle::Xlib(dh) = raw_display else {
            return None;
        };
        let dpy = dh.display?.as_ptr() as *mut Display;
        self.api = X11Api::open_for_display(dpy);
        self.api.as_ref()
    }

    fn ensure_window(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, win: &Window) {
        if self.windows.contains_key(&window_id) {
            return;
        }
        let Some(api) = self.ensure_api(event_loop) else {
            return;
        };

        let (xwindow, basic_counter, extended_counter) =
            if let Some(pre) = pre_registered().lock().ok().and_then(|mut m| m.remove(&window_id)) {
                (pre.xwindow, pre.basic_counter, pre.extended_counter)
            } else {
                let Some(xwindow) = win.window_handle().ok().and_then(|h| match h.as_raw() {
                    RawWindowHandle::Xlib(wh) if wh.window != 0 => Some(wh.window as XWindow),
                    _ => None,
                }) else {
                    return;
                };
                let (basic, ext) = api.setup_window(xwindow);
                (xwindow, basic, ext)
            };

        self.windows.insert(
            window_id,
            TrackedWindow {
                xwindow,
                basic_counter,
                extended_counter,
                drawn_sync: None,
                last_basic_acked: 0,
                last_ext_acked: 0,
                in_flight_drawn: None,
                deferred_resize_redraw: false,
            },
        );
    }

    fn set_basic_counter(api: &X11Api, tracked: &mut TrackedWindow, serial: i64) -> bool {
        let (Some(ext), Some(counter)) = (api.xext.as_ref(), tracked.basic_counter) else {
            return false;
        };
        if serial <= tracked.last_basic_acked {
            return false;
        }
        tracked.last_basic_acked = serial;
        unsafe {
            (ext.XSyncSetCounter)(api.dpy, counter, unpack_sync_serial(serial));
        }
        true
    }

    fn set_extended_counter(api: &X11Api, tracked: &mut TrackedWindow, value: i64) -> bool {
        let (Some(ext), Some(counter)) = (api.xext.as_ref(), tracked.extended_counter) else {
            return false;
        };
        if value <= tracked.last_ext_acked {
            return false;
        }
        tracked.last_ext_acked = value;
        unsafe {
            (ext.XSyncSetCounter)(api.dpy, counter, unpack_sync_serial(value));
        }
        true
    }

    /// Push a local `Expose(count=0)` event onto Xlib's in-memory queue so
    /// `winit` skips `epoll_wait` and dispatches `RedrawRequested` immediately.
    fn push_local_redraw(api: &X11Api, xwindow: XWindow) {
        unsafe {
            let mut ev: XEvent = std::mem::zeroed();
            let expose: &mut XExposeEvent = ev.as_mut();
            expose.type_ = Expose;
            expose.display = api.dpy;
            expose.window = xwindow;
            expose.width = 1;
            expose.height = 1;
            expose.count = 0;
            (api.xlib.XPutBackEvent)(api.dpy, &mut ev);
        }
    }
}

impl CustomApplicationHandler for X11ResizeSync {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        let _ = self.ensure_api(event_loop);
        EventResult::Propagate
    }

    fn new_events(&mut self, event_loop: &ActiveEventLoop, _cause: StartCause) -> EventResult {
        let _ = self.ensure_api(event_loop);
        EventResult::Propagate
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        winit_window: Option<&Window>,
        _slint_window: Option<&slint::Window>,
        event: &WindowEvent,
    ) -> EventResult {
        if matches!(event, WindowEvent::Destroyed) {
            if let Some(removed) = self.windows.remove(&window_id) {
                if let Ok(mut map) = wire_map().lock() {
                    map.remove(&removed.xwindow);
                }
                if let Some(api) = self.api.as_ref()
                    && let Some(ext) = api.xext.as_ref()
                {
                    let mut destroyed = false;
                    if let Some(c) = removed.basic_counter {
                        unsafe {
                            (ext.XSyncDestroyCounter)(api.dpy, c);
                        }
                        destroyed = true;
                    }
                    if let Some(c) = removed.extended_counter {
                        unsafe {
                            (ext.XSyncDestroyCounter)(api.dpy, c);
                        }
                        destroyed = true;
                    }
                    if destroyed {
                        unsafe {
                            (api.xlib.XFlush)(api.dpy);
                        }
                    }
                }
            }
            return EventResult::Propagate;
        }

        let Some(win) = winit_window else {
            return EventResult::Propagate;
        };
        self.ensure_window(event_loop, window_id, win);

        let now = Instant::now();
        match event {
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                let mut hold_for_vblank = false;
                if let Some(tracked) = self.windows.get_mut(&window_id) {
                    if let Ok(map) = wire_map().lock() {
                        let last_drawn =
                            map.get(&tracked.xwindow).map_or(0, |e| e.last_frame_drawn);
                        tracked.refresh_in_flight(last_drawn, now);
                    }
                    if tracked.in_flight_drawn.is_some() {
                        tracked.deferred_resize_redraw = true;
                        hold_for_vblank = true;
                    } else {
                        tracked.deferred_resize_redraw = false;
                    }
                }
                if !hold_for_vblank {
                    // Bypass Slint's X11 TimerBasedFrameThrottle (6-16 ms timer lag):
                    // winit drains all queued ConfigureNotify events first and then
                    // dispatches RedrawRequested in the exact same iteration.
                    win.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => {
                if let Some(tracked) = self.windows.get_mut(&window_id) {
                    let mut last_drawn = 0;
                    if let Ok(map) = wire_map().lock()
                        && let Some(entry) = map.get(&tracked.xwindow)
                    {
                        last_drawn = entry.last_frame_drawn;
                    }
                    tracked.refresh_in_flight(last_drawn, now);

                    // Do not let Slint's TimerBasedFrameThrottle sneak a resize draw
                    // ahead of Mutter's `_NET_WM_FRAME_DRAWN` vblank completion; we
                    // will fire a clean redraw immediately once `_NET_WM_FRAME_DRAWN`
                    // arrives (or the 22 ms safety cap elapses).
                    if tracked.deferred_resize_redraw && tracked.in_flight_drawn.is_some() {
                        return EventResult::PreventDefault;
                    }
                    tracked.deferred_resize_redraw = false;

                    // Snapshot the ready sync request right before Slint renders and
                    // calls `glXSwapBuffers()`. Any newer ConfigureNotify pulled off
                    // the socket inside Mesa during swap stays queued for the next turn.
                    if let Ok(mut map) = wire_map().lock()
                        && let Some(entry) = map.get_mut(&tracked.xwindow)
                        && let Some(req) = entry.take_ready()
                    {
                        if req.extended && tracked.extended_counter.is_some() {
                            let target_even = next_extended_even(tracked.last_ext_acked, req.serial);
                            let begin_odd = target_even - 1;
                            if let Some(api) = self.api.as_ref()
                                && Self::set_extended_counter(api, tracked, begin_odd)
                            {
                                unsafe {
                                    (api.xlib.XFlush)(api.dpy);
                                }
                            }
                            tracked.drawn_sync = Some(PendingDrawAck::Extended(target_even));
                        } else {
                            tracked.drawn_sync = Some(PendingDrawAck::Basic(req.serial));
                        }
                    }
                }
            }
            _ => {}
        }

        EventResult::Propagate
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) -> EventResult {
        let Some(api) = self.api.as_ref() else {
            return EventResult::Propagate;
        };
        if self.windows.is_empty() {
            return EventResult::Propagate;
        }

        let xlib_queue_empty = unsafe { (api.xlib.XPending)(api.dpy) == 0 };
        let now = Instant::now();
        let mut flushed = false;
        let mut next_timeout: Option<Duration> = None;

        if let Ok(mut map) = wire_map().lock() {
            for tracked in self.windows.values_mut() {
                let last_drawn = map.get(&tracked.xwindow).map_or(0, |e| e.last_frame_drawn);

                // 1. Acknowledge sync requests whose resized frame JUST completed
                //    `glXSwapBuffers()` in `RedrawRequested`.
                if let Some(ack) = tracked.drawn_sync.take() {
                    match ack {
                        PendingDrawAck::Basic(serial) => {
                            flushed |= Self::set_basic_counter(api, tracked, serial);
                        }
                        PendingDrawAck::Extended(target_even) => {
                            if Self::set_extended_counter(api, tracked, target_even) {
                                flushed = true;
                                tracked.in_flight_drawn = Some((target_even, now));
                            }
                        }
                    }
                }

                // 2. Refresh `_NET_WM_FRAME_DRAWN` completion state. Once Mutter
                //    finishes compositing the previous frame (freeing XWayland's
                //    `wl_surface.frame` callback), immediately trigger any held
                //    resize redraw!
                if let Some(rem) = tracked.refresh_in_flight(last_drawn, now) {
                    if tracked.deferred_resize_redraw
                        || map.get(&tracked.xwindow).is_some_and(|e| e.ready.is_some())
                    {
                        next_timeout = Some(next_timeout.map_or(rem, |cur| cur.min(rem)));
                    }
                } else if tracked.deferred_resize_redraw {
                    tracked.deferred_resize_redraw = false;
                    Self::push_local_redraw(api, tracked.xwindow);
                    continue;
                }

                let Some(entry) = map.get_mut(&tracked.xwindow) else {
                    continue;
                };

                if let Some(rem) = entry.promote_expired_staged(now) {
                    next_timeout = Some(next_timeout.map_or(rem, |cur| cur.min(rem)));
                }

                // 3. If a `_NET_WM_SYNC_REQUEST` + `ConfigureNotify` pair did not
                //    change `(width, height)` (no `RedrawRequested` ran), and we
                //    aren't waiting for a previous vblank, acknowledge immediately
                //    once Xlib's queue is drained so Mutter never stalls.
                if xlib_queue_empty
                    && tracked.in_flight_drawn.is_none()
                    && !tracked.deferred_resize_redraw
                    && let Some(req) = entry.take_ready()
                {
                    if req.extended && tracked.extended_counter.is_some() {
                        let target_even = next_extended_even(tracked.last_ext_acked, req.serial);
                        flushed |= Self::set_extended_counter(api, tracked, target_even);
                    } else {
                        flushed |= Self::set_basic_counter(api, tracked, req.serial);
                    }
                }
            }
        }

        if flushed {
            unsafe {
                (api.xlib.XFlush)(api.dpy);
            }
        }

        if let Some(wait) = next_timeout {
            let deadline = now + wait;
            match event_loop.control_flow() {
                ControlFlow::Poll => {}
                ControlFlow::WaitUntil(cur) if cur <= deadline => {}
                _ => event_loop.set_control_flow(ControlFlow::WaitUntil(deadline)),
            }
        }

        EventResult::Propagate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_serial_roundtrips_64bit_boundaries() {
        for &(lo, hi, expected) in &[
            (1u32, 0i32, 1i64),
            (0xffff_ffff, 0, 0x0000_0000_ffff_ffff),
            (0, 1, 0x0000_0001_0000_0000),
            (0x89ab_cdef, 0x0123_4567, 0x0123_4567_89ab_cdef),
        ] {
            let packed = pack_sync_serial(lo, hi);
            assert_eq!(packed, expected);
            let val = unpack_sync_serial(packed);
            assert_eq!(val.lo, lo);
            assert_eq!(val.hi, hi);
        }
    }

    #[test]
    fn extended_even_target_is_strictly_increasing_and_even() {
        // Initial 0, WM asks for 2 -> begin=1 (odd), end=2 (even)
        assert_eq!(next_extended_even(0, 2), 2);
        // Initial 0, WM asks for odd 1 -> end=2 (even)
        assert_eq!(next_extended_even(0, 1), 2);
        // After 2, WM asks for 4 -> begin=3 (odd), end=4 (even)
        assert_eq!(next_extended_even(2, 4), 4);
        // Even if WM repeats 2 or sends a smaller serial, always advances strictly
        assert_eq!(next_extended_even(4, 2), 6);
        // Large jump from WM is respected and rounded to even
        assert_eq!(next_extended_even(2, 100), 100);
        assert_eq!(next_extended_even(2, 101), 102);
    }

    #[test]
    fn wire_state_waits_for_configure_before_ready_and_coalesces_serials() {
        let t0 = Instant::now();
        let mut s = WireWindowSync::default();

        s.on_sync_request(SyncRequest { serial: 10, extended: true }, t0);
        assert_eq!(s.take_ready(), None);

        s.on_configure_notify();
        s.on_sync_request(SyncRequest { serial: 12, extended: true }, t0);
        s.on_configure_notify();
        assert_eq!(s.take_ready(), Some(SyncRequest { serial: 12, extended: true }));
        assert_eq!(s.take_ready(), None);
    }

    #[test]
    fn mid_draw_wire_arrival_stays_queued_for_next_frame() {
        let t0 = Instant::now();
        let mut s = WireWindowSync::default();

        s.on_sync_request(SyncRequest { serial: 20, extended: true }, t0);
        s.on_configure_notify();

        let drawn = s.take_ready();
        assert_eq!(drawn, Some(SyncRequest { serial: 20, extended: true }));

        s.on_sync_request(SyncRequest { serial: 22, extended: true }, t0);
        s.on_configure_notify();

        assert_eq!(s.ready, Some(SyncRequest { serial: 22, extended: true }));
        assert_eq!(s.take_ready(), Some(SyncRequest { serial: 22, extended: true }));
    }

    #[test]
    fn frame_drawn_clears_in_flight_and_timeout_releases_stalled_wait() {
        let t0 = Instant::now();
        let mut w = TrackedWindow {
            xwindow: 1,
            basic_counter: None,
            extended_counter: Some(2),
            drawn_sync: None,
            last_basic_acked: 0,
            last_ext_acked: 4,
            in_flight_drawn: Some((4, t0)),
            deferred_resize_redraw: true,
        };

        // Older _NET_WM_FRAME_DRAWN(2) does not release wait for 4.
        assert!(w.refresh_in_flight(2, t0 + Duration::from_millis(3)).is_some());
        assert!(w.in_flight_drawn.is_some());

        // Matching _NET_WM_FRAME_DRAWN(4) releases immediately.
        assert!(w.refresh_in_flight(4, t0 + Duration::from_millis(6)).is_none());
        assert!(w.in_flight_drawn.is_none());

        // Safety timeout releases even if WM never replies (e.g. occluded window).
        w.in_flight_drawn = Some((6, t0));
        assert!(w.refresh_in_flight(4, t0 + FRAME_DRAWN_TIMEOUT).is_none());
        assert!(w.in_flight_drawn.is_none());
    }

    #[test]
    fn orphaned_staged_sync_promotes_after_failsafe_timeout() {
        let t0 = Instant::now();
        let mut s = WireWindowSync::default();
        s.on_sync_request(SyncRequest { serial: 7, extended: false }, t0);

        let rem = s.promote_expired_staged(t0 + Duration::from_millis(10));
        assert!(rem.is_some());
        assert_eq!(s.ready, None);

        let rem_done = s.promote_expired_staged(t0 + STAGED_SYNC_TIMEOUT);
        assert_eq!(rem_done, None);
        assert_eq!(s.take_ready(), Some(SyncRequest { serial: 7, extended: false }));
    }
}
