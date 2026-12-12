// SPDX-License-Identifier: MIT OR Apache-2.0
//! The X11 [`Backend`]: x11rb (libxcb-backed) + DRI3 + Present.
//!
//! A handful of decisions here are load-bearing enough to spell out once,
//! rather than leave implicit in the code below:
//!
//! - **`XCBConnection`, not `RustConnection`.** `ghostframe-server` (the
//!   server side) uses x11rb's pure-Rust `RustConnection`, which has no
//!   `libxcb` dependency. This backend cannot: keycode -> keysym
//!   translation goes through `xkbcommon-x11`
//!   (`xkb_x11_keymap_new_from_device` and friends), and that C API needs
//!   a real `xcb_connection_t*`. Only x11rb's `XCBConnection` (feature
//!   `allow-unsafe-code`, linked against `libxcb`) can hand one over via
//!   `as-raw-xcb-connection`. This is the same choice other Rust X11
//!   clients that need XKB make (e.g. winit's x11 backend) -- it is not
//!   specific to this crate's needs, but it is a real, new runtime
//!   dependency on `libxcb.so` that `ghostframe-server` does not have.
//!
//! - **Fullscreen before the first map.** `X11Backend::open` sets
//!   `_NET_WM_STATE` to `_NET_WM_STATE_FULLSCREEN` via `change_property`
//!   on the window before `map_window`, so a WM that honours initial
//!   properties sizes the window correctly from the start rather than
//!   mapping windowed and immediately resizing. Not every WM honours
//!   this; if a post-map `get_property` roundtrip shows the state didn't
//!   take, `open` falls back to the ICCCM/EWMH client-message route (a
//!   `_NET_WM_STATE` `ClientMessage` to the root window).
//!
//! - **We clear the surround ourselves.** Unlike Wayland, where
//!   xdg-shell requires the compositor to letterbox a fullscreen surface
//!   smaller than the output, X11 gives no such guarantee: `present`
//!   only paints the centred rectangle the image occupies, and whatever
//!   was on screen before (WM/root background, a previous larger image)
//!   would otherwise show through the border. `X11Backend::clear_surround`
//!   fills the four border bands with `PolyFillRectangle`, called only
//!   when the placement actually changes (a resize, or the first frame)
//!   -- not per frame, which at 1080p would be a real cost and would
//!   undo the point of damage tracking. [`X11Backend`] also clears the
//!   *entire* window on every `ConfigureNotify`, since a resize can
//!   change the image's position by more than the border bands track
//!   (the old content is at stale coordinates until the next `present`).
//!
//! - **One `Pixmap` per `buffer_id`, cached.** Mirrors
//!   `wayland.rs`'s `AppData::buffer_for`: the GPU export ring recycles a
//!   small fixed set of dmabufs, so `X11Backend::pixmap_for` only calls
//!   `dri3_pixmap_from_buffers` when a `buffer_id` is new or its
//!   dimensions/modifier changed (e.g. across a resize). The imported
//!   `Pixmap` is presented again on every subsequent frame that reuses
//!   the same `buffer_id`, exactly like re-attaching the same
//!   `wl_buffer`: it wraps the same underlying GEM object, so it always
//!   shows whatever the exporter most recently wrote into it.
//!
//! - **The dmabuf fd is `dup`'d before import.** `frame.fd` is owned by
//!   the library's export ring for as long as `buffer_id` stays live (see
//!   `PublishedFrame::fd`'s doc: "do not close it"). `dri3_pixmap_from_buffers`
//!   hands the fd to the X server, which takes ownership of *its* copy;
//!   x11rb's `RawFdContainer` (an `OwnedFd` on Unix) closes whatever we
//!   give it once the request is sent. Handing over `frame.fd` directly
//!   would close the exporter's fd out from under it -- the session would
//!   then die after exactly one frame per `buffer_id`. `dup_fd` gives
//!   the request its own fd to own and close.
//!
//! - **A likely colour-channel caveat, left unresolved.** DRI3's
//!   `PixmapFromBuffers` has no explicit pixel-format field; the pixel
//!   layout is inferred entirely from `depth`/`bpp` using the same fixed
//!   table Mesa's DRI3 loader uses (depth 24/bpp 32 -> `XRGB8888`, depth
//!   32/bpp 32 -> `ARGB8888` -- blue at the lowest memory address in
//!   both). `ghostframe-client-gpu`'s export path always produces
//!   `DRM_FORMAT_ABGR8888` (red at the lowest address -- see
//!   `wayland.rs`'s `DRM_FORMAT_ABGR8888` doc, which Wayland is told
//!   about explicitly via the dmabuf protocol's fourcc field). DRI3 has
//!   no equivalent field to tell the server "this is actually ABGR". The
//!   result is very likely a systematic red/blue channel swap on real
//!   hardware -- worth confirming at the same time this backend gets its
//!   first manual X11 test, since nothing in this build (no display, no
//!   GPU) can catch it. Fixing it, if confirmed, belongs in
//!   `ghostframe-client-gpu`'s export path or a per-backend format
//!   choice, not here.

use std::collections::HashMap;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

use x11rb::atom_manager;
use x11rb::connection::Connection as X11Connection;
use x11rb::protocol::Event;
use x11rb::protocol::dri3::ConnectionExt as Dri3ConnectionExt;
use x11rb::protocol::present;
use x11rb::protocol::present::ConnectionExt as PresentConnectionExt;
use x11rb::protocol::xfixes::{self, ConnectionExt as XfixesConnectionExt};
use x11rb::protocol::xproto::{self, ConnectionExt as XprotoConnectionExt};
use x11rb::wrapper::ConnectionExt as WrapperConnectionExt;
use x11rb::xcb_ffi::XCBConnection;

use xkbcommon::xkb;

use ghostframe_client_native::{PublishedFrame, Rect, SincePrevious};

use crate::geometry::Placement;
use crate::window::{Backend, WindowError, WindowEvent};

atom_manager! {
    pub Atoms: AtomsCookie {
        WM_PROTOCOLS,
        WM_DELETE_WINDOW,
        WM_CHANGE_STATE,
        _NET_WM_STATE,
        _NET_WM_STATE_FULLSCREEN,
    }
}

/// The ICCCM `WM_STATE` "iconic" value (`IconicState`). Not exposed as a
/// constant by x11rb (its `properties` module only surfaces the enum used
/// for reading `WM_HINTS`, not the raw wire value this client message
/// needs), so it's spelled out here with its source.
/// Bound on `X11Backend::present_sent`. Completions normally arrive within a
/// frame or two; this only stops the map growing if they never do.
const PRESENT_TIMING_CAP: usize = 64;

const ICCCM_ICONIC_STATE: u32 = 3;

/// EWMH `_NET_WM_STATE` client message `source_indication`/`action` values
/// (`_NET_WM_STATE_ADD` = 1). Also not an x11rb constant.
const NET_WM_STATE_ADD: u32 = 1;

/// A key-press classification: an ordinary button click, or a scroll
/// notch. X11 reports wheel motion as button numbers 4-7 rather than a
/// distinct event type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonKind {
    /// An X11-numbered button (1 = left, 2 = middle, 3 = right, and
    /// anything else the server hands us -- forwarded unchanged, unlike
    /// the Wayland backend's evdev remapping, since X11's numbering
    /// already matches the wire).
    Click(u8),
    /// One wheel notch. Magnitude is fixed at 1 (matching the "one tick"
    /// convention the wire already uses -- see
    /// `ghostframe-web-client/src/input/wire.ts`'s `wheel` handler, which
    /// also normalises to +-1 regardless of the browser's reported
    /// `deltaY`/`deltaX` magnitude); X11's button click carries no
    /// magnitude of its own to preserve.
    Scroll { dx: i16, dy: i16 },
}

/// Classify a `ButtonPress`/`ButtonRelease` `detail` field.
///
/// Buttons 4/5 are the vertical wheel (4 = up, 5 = down); 6/7 are the
/// horizontal wheel (6 = left, 7 = right) -- the standard X.Org/XFree86
/// numbering. Silently forwarding button 4 as an ordinary click is the
/// kind of bug that looks like "scrolling pastes things": see this
/// module's test `wheel_buttons_are_not_forwarded_as_clicks`.
fn classify_button(detail: u8) -> ButtonKind {
    match detail {
        4 => ButtonKind::Scroll { dx: 0, dy: -1 },
        5 => ButtonKind::Scroll { dx: 0, dy: 1 },
        6 => ButtonKind::Scroll { dx: -1, dy: 0 },
        7 => ButtonKind::Scroll { dx: 1, dy: 0 },
        other => ButtonKind::Click(other),
    }
}

/// The four border bands `placement` leaves uncovered inside a
/// `placement.out_w` x `placement.out_h` window -- top, bottom, left,
/// right, in that order, omitting any band with zero area (an image
/// pinned to an edge, or one that exactly fills an axis). Pure so it can
/// be tested without a connection: see this module's
/// `surround_rects` tests.
fn surround_rects(p: &Placement) -> Vec<xproto::Rectangle> {
    let out_w = p.out_w as i32;
    let out_h = p.out_h as i32;
    let img_right = p.origin_x.saturating_add(p.image_w as i32).min(out_w);
    let img_bottom = p.origin_y.saturating_add(p.image_h as i32).min(out_h);
    let origin_x = p.origin_x.clamp(0, out_w);
    let origin_y = p.origin_y.clamp(0, out_h);

    let mut rects = Vec::with_capacity(4);
    if origin_y > 0 {
        rects.push(rect(0, 0, out_w, origin_y));
    }
    if img_bottom < out_h {
        rects.push(rect(0, img_bottom, out_w, out_h - img_bottom));
    }
    if origin_x > 0 {
        rects.push(rect(0, origin_y, origin_x, img_bottom - origin_y));
    }
    if img_right < out_w {
        rects.push(rect(
            img_right,
            origin_y,
            out_w - img_right,
            img_bottom - origin_y,
        ));
    }
    rects.retain(|r| r.width > 0 && r.height > 0);
    rects
}

/// Build an `xproto::Rectangle` from `i32` pixel coordinates, clamping to
/// what the wire type (`i16`/`u16`) can hold. X11 window coordinates are
/// `i16` at the protocol level anyway, so this is a defensive floor/ceiling
/// rather than something expected to bite in practice.
fn rect(x: i32, y: i32, w: i32, h: i32) -> xproto::Rectangle {
    xproto::Rectangle {
        x: x.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        y: y.clamp(i16::MIN as i32, i16::MAX as i32) as i16,
        width: w.clamp(0, u16::MAX as i32) as u16,
        height: h.clamp(0, u16::MAX as i32) as u16,
    }
}

/// More damage rectangles than this and the region costs more to build than
/// the copy it saves; present the whole pixmap instead.
/// `DRM_FORMAT_ARGB8888`, the one format DRI3 can be told about (depth 32,
/// bpp 32): its `PixmapFromBuffers` carries no fourcc, so a frame in any other
/// format would render with its channels exchanged and nothing would say so.
const DRI3_DRM_FORMAT: u32 = 0x3432_5241;

/// Refuse a frame whose pixel format DRI3 cannot describe.
fn check_dri3_format(drm_format: u32) -> Result<(), WindowError> {
    if drm_format == DRI3_DRM_FORMAT {
        Ok(())
    } else {
        Err(WindowError::X11(format!(
            "frame format {drm_format:#010x} is not ARGB8888; DRI3 cannot import it"
        )))
    }
}

const MAX_UPDATE_RECTS: usize = 64;

/// Most presents tracked as unconfirmed before the chain gives up and the
/// next present is whole. Completions normally arrive within a frame or two.
const MAX_UNCONFIRMED: usize = 32;

/// What each Present sent must cover, so a present can be limited to what
/// changed without trusting that every earlier present will be executed.
///
/// Two things must hold for a partial update to be right:
///
/// - The ring's damage is relative to the previously *published* frame, so it
///   is relative to the window only if that frame is the last one sent
///   (`shown`). A frame the host skipped, a cleared or exposed window, a moved
///   image, a fresh pixmap or a failed present call [`PresentChain::invalidate`];
///   the next present is then whole.
/// - A queued present may never reach the window, or reach it late. Xorg and
///   Xwayland scrap a queued present (`CompleteMode::SKIP`) only when a newer
///   one *without* an update area arrives for the same vblank; other servers,
///   a window moving between CRTCs or a failed vblank queue can reorder or
///   drop them anyway. So the update area also covers everything sent before
///   it that has not been settled. `unconfirmed` holds what each such present
///   covered (`None` = the whole pixmap) and how it ended; see
///   [`PresentChain::on_complete`].
#[derive(Debug, Default)]
struct PresentChain {
    shown: Option<u32>,
    /// Presents not yet settled, oldest first.
    unconfirmed: std::collections::VecDeque<Unconfirmed>,
}

/// How a present ended, as reported by its own `PresentCompleteNotify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Pending,
    Executed,
    Skipped,
}

#[derive(Debug)]
struct Unconfirmed {
    serial: u32,
    /// What this present's update area covered, including everything that was
    /// unsettled when it was sent; `None` = the whole pixmap.
    covered: Option<Vec<Rect>>,
    phase: Phase,
}

impl PresentChain {
    /// The window's content is no longer known to be a given frame.
    fn invalidate(&mut self) {
        self.shown = None;
    }

    /// Start of a present: drop the chain if this frame's placement or
    /// pixmap differs from what the previous one used.
    fn begin(&mut self, placement_changed: bool, pixmap_is_new: bool) {
        if placement_changed || pixmap_is_new {
            self.invalidate();
        }
    }

    /// The area the next present must update, or `None` when it must be the
    /// whole pixmap: the chain is broken, or a still-unsettled present was
    /// itself whole (if scrapped, nothing short of whole makes up for it).
    fn damage(&self, since: Option<&SincePrevious>) -> Option<Vec<Rect>> {
        let since = since?;
        if self.shown != Some(since.frame_id) || self.unconfirmed.len() > MAX_UNCONFIRMED {
            return None;
        }
        let mut out: Vec<Rect> = Vec::new();
        let earlier = self.unconfirmed.iter().map(|u| &u.covered);
        for rects in earlier.chain(std::iter::once(&Some(since.damage.clone()))) {
            for r in rects.as_ref()? {
                if !out.contains(r) {
                    out.push(*r);
                }
            }
        }
        Some(out)
    }

    /// A present for `frame_id` was accepted by the server as `serial`,
    /// covering `covered` (`None` = the whole pixmap).
    fn sent(&mut self, frame_id: u32, serial: u32, covered: Option<Vec<Rect>>) {
        self.shown = Some(frame_id);
        self.unconfirmed.push_back(Unconfirmed {
            serial,
            covered,
            phase: Phase::Pending,
        });
        while self.unconfirmed.len() > MAX_UNCONFIRMED + 1 {
            self.unconfirmed.pop_front();
        }
    }

    /// `serial` completed, executed or skipped. Only that entry is marked:
    /// completions arrive out of order (a scrap reports the scrapped present
    /// at once, while an older one is still queued), and one present having
    /// run says nothing about whether an older one still will -- over newer
    /// content. Entries are dropped from the front once settled; a skipped
    /// one only if a later present exists, since that present's area includes
    /// the skipped one's. The newest entry, if skipped, is kept so the next
    /// present owes its damage.
    fn on_complete(&mut self, serial: u32, skipped: bool) {
        if let Some(u) = self.unconfirmed.iter_mut().find(|u| u.serial == serial) {
            u.phase = if skipped {
                Phase::Skipped
            } else {
                Phase::Executed
            };
        }
        while let Some(front) = self.unconfirmed.front() {
            let settled = match front.phase {
                Phase::Pending => false,
                Phase::Executed => true,
                Phase::Skipped => self.unconfirmed.len() > 1,
            };
            if !settled {
                break;
            }
            self.unconfirmed.pop_front();
        }
    }
}

/// Turn pixel `damage` into Present update-area rectangles for a
/// `frame_w` x `frame_h` pixmap. `None` means "the whole pixmap": the damage
/// covers everything, or is too fragmented to be worth a region.
///
/// Present's update-area is relative to the pixmap, not the window (the
/// request's x/y offset places the pixmap), so there is no translation by the
/// placement origin here. Rectangles are clipped to the pixmap and empty ones
/// dropped; an empty result is a real answer (nothing changed).
fn update_rects(damage: &[Rect], frame_w: u32, frame_h: u32) -> Option<Vec<xproto::Rectangle>> {
    let mut out = Vec::with_capacity(damage.len());
    for r in damage {
        let x1 = r.x.saturating_add(r.w).min(frame_w);
        let y1 = r.y.saturating_add(r.h).min(frame_h);
        if r.x >= x1 || r.y >= y1 {
            continue;
        }
        if r.x == 0 && r.y == 0 && x1 == frame_w && y1 == frame_h {
            return None;
        }
        // The clip above keeps every value within the frame, and a frame is
        // at most MAX_FRAME_DIMENSION (8192) per side, so i16/u16 hold them.
        out.push(xproto::Rectangle {
            x: r.x as i16,
            y: r.y as i16,
            width: (x1 - r.x) as u16,
            height: (y1 - r.y) as u16,
        });
    }
    (out.len() <= MAX_UPDATE_RECTS).then_some(out)
}

/// `dup(2)` `fd` into a fresh, owned fd. Required before handing a
/// dmabuf fd to `dri3_pixmap_from_buffers`: see this module's doc on fd
/// ownership.
fn dup_fd(fd: RawFd) -> Result<OwnedFd, WindowError> {
    // SAFETY: `dup` is called on `fd`, which the caller guarantees is a
    // valid, open descriptor for the duration of this call. `dup` either
    // returns a new descriptor this function now owns exclusively, or -1
    // on error; nothing here retains the return value on the error path.
    let duped = unsafe { libc::dup(fd) };
    if duped < 0 {
        return Err(WindowError::Io(std::io::Error::last_os_error()));
    }
    // SAFETY: `duped` was just returned by `dup` above: it is open, valid,
    // and not owned by anything else yet.
    Ok(unsafe { OwnedFd::from_raw_fd(duped) })
}

/// One cached `Pixmap` import for a ring `buffer_id`, plus enough of the
/// `PublishedFrame` it was built from to tell whether a later frame with
/// the same `buffer_id` still matches it (a resize reuses buffer ids with
/// new dimensions).
struct CachedPixmap {
    pixmap: xproto::Pixmap,
    width: u32,
    height: u32,
    modifier: u64,
}

/// Build the XKB state for `conn`'s core keyboard device via
/// `xkbcommon-x11`, and return it with the device id it was read from.
/// `Context` and `Keymap` are dropped at the end of this function -- `State`
/// takes its own internal ref to the keymap (which in turn holds the context
/// alive), so nothing here needs to outlive it.
fn init_xkb_state(conn: &XCBConnection) -> Result<(xkb::State, i32), WindowError> {
    let mut major_out = 0u16;
    let mut minor_out = 0u16;
    let mut base_event = 0u8;
    let mut base_error = 0u8;
    let ok = xkb::x11::setup_xkb_extension(
        conn,
        xkb::x11::MIN_MAJOR_XKB_VERSION,
        xkb::x11::MIN_MINOR_XKB_VERSION,
        xkb::x11::SetupXkbExtensionFlags::NoFlags,
        &mut major_out,
        &mut minor_out,
        &mut base_event,
        &mut base_error,
    );
    if !ok {
        return Err(WindowError::X11(
            "the X server does not support the XKB extension (xkb_x11_setup_xkb_extension failed)"
                .to_string(),
        ));
    }

    let device_id = xkb::x11::get_core_keyboard_device_id(conn);
    if device_id < 0 {
        return Err(WindowError::X11(
            "no core keyboard device (xkb_x11_get_core_keyboard_device_id < 0)".to_string(),
        ));
    }

    let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
    let keymap =
        xkb::x11::keymap_new_from_device(&context, conn, device_id, xkb::KEYMAP_COMPILE_NO_FLAGS);
    Ok((
        xkb::x11::state_new_from_device(&keymap, conn, device_id),
        device_id,
    ))
}

/// Turns `PresentCompleteNotify` into what
/// `Client::presentation_feedback` takes: a presentation time on
/// `CLOCK_MONOTONIC` and the output's refresh, which latch the library's
/// frame clock to the display.
///
/// The event's `ust` is the vblank the frame went out on, in microseconds of
/// the server's clock: `CLOCK_MONOTONIC` in Xorg and Xwayland (a server built
/// without it falls back to the wall clock, which is refused below). Present
/// reports no refresh, so it is measured: the time since a reference
/// completion over the vblanks since it. The long baseline matters. One
/// vblank of a timer-driven CRTC (Xvfb, a headless Xorg) jitters by half a
/// millisecond, and the library extrapolates the refresh across a quiet
/// screen, so a 3 % error would put the latch a frame off within a second.
/// The reference restarts when the latest vblank-to-vblank rate disagrees
/// with the long one by more than [`REFRESH_RESTART_PCT`] (a mode change, the
/// window moved to another output) or the counter goes back. A skipped
/// present was never shown and says nothing.
#[derive(Debug, Default)]
struct PresentTiming {
    /// `(ust, msc)` the refresh is measured from.
    origin: Option<(u64, u64)>,
    /// `(ust, msc)` of the last completion that was shown.
    last: Option<(u64, u64)>,
}

/// See [`PresentTiming`]: a short-span rate further than this from the long
/// one restarts the measurement. Well above one vblank's timer jitter (about
/// 3 % on Xvfb), well below any change of mode (60 to 50 Hz is 20 %).
const REFRESH_RESTART_PCT: u64 = 10;

impl PresentTiming {
    /// `mono_now_us` is `CLOCK_MONOTONIC` read now, in microseconds. Returns
    /// `(presented_ns, refresh_ns)` once two shown completions are known.
    fn on_complete(
        &mut self,
        ust: u64,
        msc: u64,
        skipped: bool,
        mono_now_us: u64,
    ) -> Option<(u64, u32)> {
        if skipped || ust == 0 {
            return None;
        }
        // Not on CLOCK_MONOTONIC: a wall-clock `ust` is decades away.
        if ust.abs_diff(mono_now_us) > 10_000_000 {
            *self = Self::default();
            return None;
        }
        let rate = |(u0, m0): (u64, u64)| -> Option<u64> {
            (msc > m0 && ust > u0).then(|| (ust - u0) * 1000 / (msc - m0))
        };
        let Some(last) = self.last.replace((ust, msc)) else {
            self.origin = Some((ust, msc));
            return None;
        };
        // A counter that went back or stood still (another CRTC, two
        // completions on one vblank) measures nothing: start again here.
        let Some(short) = rate(last) else {
            self.origin = Some((ust, msc));
            return None;
        };
        let long = self.origin.and_then(rate).unwrap_or(short);
        let refresh_ns = if long.abs_diff(short) * 100 > long * REFRESH_RESTART_PCT {
            self.origin = Some(last);
            short
        } else {
            long
        };
        Some((ust.checked_mul(1000)?, u32::try_from(refresh_ns).ok()?))
    }
}

/// `CLOCK_MONOTONIC` now, in microseconds.
fn monotonic_now_us() -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the duration of the call.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return None;
    }
    Some(u64::try_from(ts.tv_sec).ok()? * 1_000_000 + u64::try_from(ts.tv_nsec).ok()? / 1000)
}

/// The X11 [`Backend`]: x11rb + DRI3 + Present. See the module doc for the
/// load-bearing decisions.
pub struct X11Backend {
    conn: XCBConnection,
    window: xproto::Window,
    root: xproto::Window,
    atoms: Atoms,
    gc: xproto::Gcontext,
    depth: u8,
    width: u32,
    height: u32,
    pixmaps: HashMap<u32, CachedPixmap>,
    /// The last `Placement` the surround was cleared for; `None` before
    /// the first `present`. Re-cleared only when this changes -- see the
    /// module doc.
    last_placement: Option<Placement>,
    next_serial: u32,
    /// XFixes region reused as Present's update area, or `None` when the
    /// server has no XFixes (every present then updates the whole pixmap).
    update_region: Option<xfixes::Region>,
    /// Which frame the window shows; unknown forces a whole-pixmap present.
    chain: PresentChain,
    /// Last `(window_w, window_h, frame_w, frame_h, origin_x, origin_y)` that
    /// was logged, so the geometry line appears on change rather than per frame.
    last_geom_logged: Option<(u32, u32, u32, u32, i32, i32)>,
    /// `present` serial -> `frame_id`, for frames the server has not yet
    /// reported idle. Keyed on serial because `PresentIdleNotify` carries it
    /// and a pixmap can be presented more than once.
    presented: HashMap<u32, u32>,
    /// `present` serial -> when `present_pixmap` was sent, answered by
    /// `PresentCompleteNotify`. Diagnostic only: the debug log of how long the
    /// X server (vblank wait, copy) took to put a frame on screen -- the one
    /// leg of input-to-photon latency nothing else measures. Bounded by
    /// [`PRESENT_TIMING_CAP`] in case completions stop arriving.
    present_sent: HashMap<u32, std::time::Instant>,
    /// Frames the server has finished with, drained by `take_idle_frames`.
    idle_frames: Vec<u32>,
    /// The display's timing, from `PresentCompleteNotify`.
    present_timing: PresentTiming,
    /// The newest shown frame not yet handed to the library, drained by
    /// `take_presentation`: (`CLOCK_MONOTONIC` ns, refresh ns).
    latest_presentation: Option<(u64, u32)>,
    /// Tracked from this window's own key events, so it misses every key
    /// released while another window had focus; re-read from the server on
    /// `FocusIn` (see `poll_events`).
    xkb_state: xkb::State,
    xkb_device_id: i32,
    events: Vec<WindowEvent>,
}

impl X11Backend {
    pub(super) fn open(title: &str) -> Result<Self, WindowError> {
        let (conn, screen_num) = XCBConnection::connect(None)
            .map_err(|e| WindowError::X11(format!("connecting to the X server: {e}")))?;

        // DRI3 1.2 is required for `PixmapFromBuffers` (the
        // modifier-aware, multi-plane import this backend relies on);
        // query both extensions up front so a server lacking either fails
        // here, with a clear message, rather than on the first `present`.
        conn.dri3_query_version(1, 2)
            .map_err(|e| WindowError::X11(format!("DRI3 QueryVersion: {e}")))?
            .reply()
            .map_err(|e| WindowError::X11(format!("DRI3 extension unavailable: {e}")))?;
        conn.present_query_version(1, 0)
            .map_err(|e| WindowError::X11(format!("Present QueryVersion: {e}")))?
            .reply()
            .map_err(|e| WindowError::X11(format!("Present extension unavailable: {e}")))?;

        let atoms = Atoms::new(&conn)
            .map_err(|e| WindowError::X11(format!("interning atoms: {e}")))?
            .reply()
            .map_err(|e| WindowError::X11(format!("interning atoms: {e}")))?;

        let screen = conn.setup().roots[screen_num].clone();
        let root = screen.root;
        let depth = screen.root_depth;
        let visual = screen.root_visual;

        let window = conn
            .generate_id()
            .map_err(|e| WindowError::X11(format!("generate_id (window): {e}")))?;
        let gc = conn
            .generate_id()
            .map_err(|e| WindowError::X11(format!("generate_id (gc): {e}")))?;

        // Sized to the screen as a starting guess; the WM's first
        // `ConfigureNotify` (awaited below) supplies the real fullscreen
        // size, same as the Wayland backend waits for its first
        // `configure`.
        let init_width = screen.width_in_pixels;
        let init_height = screen.height_in_pixels;

        let win_aux = xproto::CreateWindowAux::new()
            .event_mask(
                xproto::EventMask::KEY_PRESS
                    | xproto::EventMask::KEY_RELEASE
                    | xproto::EventMask::BUTTON_PRESS
                    | xproto::EventMask::BUTTON_RELEASE
                    | xproto::EventMask::POINTER_MOTION
                    | xproto::EventMask::STRUCTURE_NOTIFY
                    | xproto::EventMask::EXPOSURE
                    | xproto::EventMask::FOCUS_CHANGE,
            )
            .background_pixel(screen.black_pixel);

        conn.create_window(
            depth,
            window,
            root,
            0,
            0,
            init_width,
            init_height,
            0,
            xproto::WindowClass::INPUT_OUTPUT,
            visual,
            &win_aux,
        )
        .map_err(|e| WindowError::X11(format!("create_window: {e}")))?;

        conn.create_gc(
            gc,
            window,
            &xproto::CreateGCAux::new().foreground(screen.black_pixel),
        )
        .map_err(|e| WindowError::X11(format!("create_gc: {e}")))?;

        conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_NAME,
            xproto::AtomEnum::STRING,
            title.as_bytes(),
        )
        .map_err(|e| WindowError::X11(format!("WM_NAME: {e}")))?;
        conn.change_property8(
            xproto::PropMode::REPLACE,
            window,
            xproto::AtomEnum::WM_CLASS,
            xproto::AtomEnum::STRING,
            b"ghostframe\0ghostframe\0",
        )
        .map_err(|e| WindowError::X11(format!("WM_CLASS: {e}")))?;
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            atoms.WM_PROTOCOLS,
            xproto::AtomEnum::ATOM,
            &[atoms.WM_DELETE_WINDOW],
        )
        .map_err(|e| WindowError::X11(format!("WM_PROTOCOLS: {e}")))?;

        // Fullscreen BEFORE mapping -- a `change_property` on the
        // unmapped window, per the module doc. Avoids the flash of a
        // windowed frame a post-map client message produces.
        conn.change_property32(
            xproto::PropMode::REPLACE,
            window,
            atoms._NET_WM_STATE,
            xproto::AtomEnum::ATOM,
            &[atoms._NET_WM_STATE_FULLSCREEN],
        )
        .map_err(|e| WindowError::X11(format!("_NET_WM_STATE: {e}")))?;

        // Ask for PresentIdleNotify so the caller can hold an export buffer until

        // the server is genuinely finished with it. Without this the buffer is

        // recycled as soon as `present` returns and the next publish blits into

        // one the server may still be reading -- a flickering, partially-updated

        // image. See `Backend::defers_buffer_release`.

        let present_eid = conn
            .generate_id()
            .map_err(|e| WindowError::X11(format!("generate_id (present eid): {e}")))?;

        conn.present_select_input(
            present_eid,
            window,
            present::EventMask::IDLE_NOTIFY | present::EventMask::COMPLETE_NOTIFY,
        )
        .map_err(|e| WindowError::X11(format!("present_select_input: {e}")))?;

        conn.map_window(window)
            .map_err(|e| WindowError::X11(format!("map_window: {e}")))?;
        conn.flush()
            .map_err(|e| WindowError::X11(format!("flush after map: {e}")))?;

        // Block for the WM's first configure: only then do we know the
        // real (fullscreen) surface size.
        let (width, height) = loop {
            let event = conn
                .wait_for_event()
                .map_err(|e| WindowError::X11(format!("waiting for the initial configure: {e}")))?;
            if let Event::ConfigureNotify(ev) = event
                && ev.window == window
            {
                break (u32::from(ev.width), u32::from(ev.height));
            }
        };

        // Fallback: not every WM applies `_NET_WM_STATE` from an
        // unmapped window's initial properties. If a post-map
        // `get_property` roundtrip shows the fullscreen state didn't
        // take, ask again the EWMH way: a client message to the root
        // window.
        let has_fullscreen = conn
            .get_property(
                false,
                window,
                atoms._NET_WM_STATE,
                xproto::AtomEnum::ATOM,
                0,
                1024,
            )
            .map_err(|e| WindowError::X11(format!("_NET_WM_STATE get_property: {e}")))?
            .reply()
            .map(|reply| {
                reply
                    .value32()
                    .map(|mut values| values.any(|atom| atom == atoms._NET_WM_STATE_FULLSCREEN))
                    .unwrap_or(false)
            })
            .unwrap_or(false);

        if !has_fullscreen {
            let event = xproto::ClientMessageEvent::new(
                32,
                window,
                atoms._NET_WM_STATE,
                [
                    NET_WM_STATE_ADD,
                    atoms._NET_WM_STATE_FULLSCREEN,
                    0,
                    1, // source indication: normal application
                    0,
                ],
            );
            conn.send_event(
                false,
                root,
                xproto::EventMask::SUBSTRUCTURE_NOTIFY | xproto::EventMask::SUBSTRUCTURE_REDIRECT,
                event,
            )
            .map_err(|e| WindowError::X11(format!("_NET_WM_STATE client message: {e}")))?;
            conn.flush()
                .map_err(|e| WindowError::X11(format!("flush after fullscreen fallback: {e}")))?;
        }

        // Optional: partial Present updates need a region, but a server
        // without XFixes still works by updating the whole pixmap.
        let update_region = Self::create_update_region(&conn);

        let (xkb_state, xkb_device_id) = init_xkb_state(&conn)?;

        let mut backend = Self {
            conn,
            window,
            root,
            atoms,
            gc,
            depth,
            width,
            height,
            pixmaps: HashMap::new(),
            last_placement: None,
            next_serial: 0,
            update_region,
            chain: PresentChain::default(),
            last_geom_logged: None,
            presented: HashMap::new(),
            present_sent: HashMap::new(),
            idle_frames: Vec::new(),
            present_timing: PresentTiming::default(),
            latest_presentation: None,
            xkb_state,
            xkb_device_id,
            events: Vec::new(),
        };
        backend.clear_window()?;
        Ok(backend)
    }

    /// Create the one XFixes region reused for every Present update area.
    /// `None` when XFixes is unavailable or the allocation fails.
    fn create_update_region(conn: &XCBConnection) -> Option<xfixes::Region> {
        let version = conn.xfixes_query_version(2, 0).ok()?.reply().ok()?;
        if version.major_version < 2 {
            return None;
        }
        let region = conn.generate_id().ok()?;
        conn.xfixes_create_region(region, &[]).ok()?.check().ok()?;
        Some(region)
    }

    /// Fill the entire window black. Called on every real
    /// `ConfigureNotify` (a resize can move the image's old content to
    /// stale coordinates, which a border-only clear wouldn't reach) and
    /// once at the end of `open`.
    fn clear_window(&mut self) -> Result<(), WindowError> {
        self.chain.invalidate();
        let rectangle = rect(0, 0, self.width as i32, self.height as i32);
        self.conn
            .poly_fill_rectangle(self.window, self.gc, &[rectangle])
            .map_err(|e| WindowError::X11(format!("clearing the window: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| WindowError::X11(format!("flush after clear: {e}")))?;
        Ok(())
    }

    /// Fill the border bands `placement` leaves uncovered. Only called
    /// when `placement` differs from the last call -- see the module doc.
    fn clear_surround(&mut self, placement: &Placement) -> Result<(), WindowError> {
        let rects = surround_rects(placement);
        if rects.is_empty() {
            return Ok(());
        }
        self.conn
            .poly_fill_rectangle(self.window, self.gc, &rects)
            .map_err(|e| WindowError::X11(format!("clearing the surround: {e}")))?;
        Ok(())
    }

    /// The cached `Pixmap` for `frame.buffer_id`, importing (or
    /// re-importing, if the buffer's shape changed under a resize) only
    /// when necessary. Mirrors `wayland.rs`'s `AppData::buffer_for`.
    fn pixmap_for(&mut self, frame: &PublishedFrame) -> Result<xproto::Pixmap, WindowError> {
        if let Some(cached) = self.pixmaps.get(&frame.buffer_id)
            && cached.width == frame.width
            && cached.height == frame.height
            && cached.modifier == frame.modifier
        {
            return Ok(cached.pixmap);
        }

        check_dri3_format(frame.drm_format)?;
        let plane0 = frame
            .planes
            .first()
            .ok_or_else(|| WindowError::X11("PublishedFrame has no planes".to_string()))?;
        let stride0: u32 = plane0.stride.try_into().map_err(|_| {
            WindowError::X11(format!(
                "plane 0 stride {} does not fit in the protocol's u32",
                plane0.stride
            ))
        })?;
        let offset0: u32 = plane0.offset.try_into().map_err(|_| {
            WindowError::X11(format!(
                "plane 0 offset {} does not fit in the protocol's u32",
                plane0.offset
            ))
        })?;
        let width: u16 = frame.width.try_into().map_err(|_| {
            WindowError::X11(format!("frame width {} does not fit in u16", frame.width))
        })?;
        let height: u16 = frame.height.try_into().map_err(|_| {
            WindowError::X11(format!("frame height {} does not fit in u16", frame.height))
        })?;

        // dup before handing off -- see the module doc on fd ownership.
        let owned_fd = dup_fd(frame.fd)?;

        let pixmap = self
            .conn
            .generate_id()
            .map_err(|e| WindowError::X11(format!("generate_id (pixmap): {e}")))?;
        self.conn
            .dri3_pixmap_from_buffers(
                pixmap,
                self.window,
                width,
                height,
                stride0,
                offset0,
                0,
                0,
                0,
                0,
                0,
                0,
                self.depth,
                32, // bpp: matches the 4-byte-per-pixel export format
                frame.modifier,
                vec![owned_fd],
            )
            .map_err(|e| WindowError::X11(format!("dri3_pixmap_from_buffers: {e}")))?;

        let stale = self.pixmaps.insert(
            frame.buffer_id,
            CachedPixmap {
                pixmap,
                width: frame.width,
                height: frame.height,
                modifier: frame.modifier,
            },
        );
        // A `buffer_id` reused with a different shape (a resize) leaves
        // the old Pixmap with nothing left pointing at it -- free it
        // explicitly rather than leaking the server-side resource.
        if let Some(stale) = stale {
            let _ = self.conn.free_pixmap(stale.pixmap);
        }

        Ok(pixmap)
    }
}

impl Backend for X11Backend {
    /// X11/DRI3 imports through `PixmapFromBuffers`, which this backend gives
    /// the frame's modifier. In practice only `DRM_FORMAT_MOD_LINEAR` is safe to
    /// assume: an X server that cannot handle a vendor-tiled or compressed
    /// modifier does not reject the pixmap, it draws garbage.
    ///
    /// Declaring LINEAR rather than inheriting the default empty list is what
    /// turns that into a negotiation. An empty list means "library picks", which
    /// `choose_modifier` cannot distinguish from "anything works" -- and on
    /// Mali/panfrost it duly picked AFBC, which rendered as a repeating green
    /// grid. Now a producer that cannot offer linear fails with
    /// `NoCommonModifier` instead, naming both sides' lists.
    fn preferred_dmabuf_modifiers(&self) -> Vec<u64> {
        const DRM_FORMAT_MOD_LINEAR: u64 = 0;
        vec![DRM_FORMAT_MOD_LINEAR]
    }

    fn defers_buffer_release(&self) -> bool {
        true
    }

    fn take_idle_frames(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.idle_frames)
    }

    fn take_presentation(&mut self) -> Option<(u64, u32)> {
        self.latest_presentation.take()
    }

    fn present(
        &mut self,
        frame: &PublishedFrame,
        placement: &Placement,
    ) -> Result<(), WindowError> {
        let placement_changed = self.last_placement != Some(*placement);
        if placement_changed {
            self.clear_surround(placement)?;
            self.last_placement = Some(*placement);
        }

        let cached_before = self.pixmaps.get(&frame.buffer_id).map(|c| c.pixmap);
        let pixmap = self.pixmap_for(frame)?;
        self.chain
            .begin(placement_changed, cached_before != Some(pixmap));

        // Present only what changed since the frame the window shows, when
        // that is known; otherwise the whole pixmap.
        let owed = self.chain.damage(frame.since_previous.as_ref());
        let update = owed
            .as_deref()
            .and_then(|d| update_rects(d, frame.width, frame.height));
        let update_id = match (update, self.update_region) {
            (Some(rects), Some(region)) => self
                .conn
                .xfixes_set_region(region, &rects)
                .ok()
                .map(|_| region),
            _ => None,
        };
        // What this present will cover, for the next one to make up for if
        // the server scraps it.
        let covered = update_id.and(owed);
        // Cleared before the request so a failure cannot leave a stale
        // "window shows frame N" behind.
        self.chain.invalidate();

        // The frame is presented 1:1 -- `Placement::centre` crops rather than
        // scales -- so a window smaller than the frame silently shows only its
        // top-left corner. That is indistinguishable, from the outside, from
        // the client rendering a partial frame, so log the numbers that tell
        // them apart. Once per change, not per frame.
        let geom = (
            self.width,
            self.height,
            frame.width,
            frame.height,
            placement.origin_x,
            placement.origin_y,
        );
        if self.last_geom_logged != Some(geom) {
            self.last_geom_logged = Some(geom);
            if frame.width > self.width || frame.height > self.height {
                tracing::warn!(
                    window_w = self.width,
                    window_h = self.height,
                    frame_w = frame.width,
                    frame_h = frame.height,
                    "frame is larger than the window: it is CROPPED to the \
                     top-left, not scaled. The missing area is not a render bug."
                );
            } else {
                tracing::info!(
                    window_w = self.width,
                    window_h = self.height,
                    frame_w = frame.width,
                    frame_h = frame.height,
                    origin_x = placement.origin_x,
                    origin_y = placement.origin_y,
                    "presenting"
                );
            }
        }

        self.next_serial = self.next_serial.wrapping_add(1);
        self.presented.insert(self.next_serial, frame.frame_id);
        if self.present_sent.len() >= PRESENT_TIMING_CAP {
            self.present_sent.clear();
        }
        self.present_sent
            .insert(self.next_serial, std::time::Instant::now());
        self.conn
            .present_pixmap(
                self.window,
                pixmap,
                self.next_serial,
                0, // valid region: None -- the whole pixmap is valid
                // Update region: the damage since the frame the window shows,
                // or None -- treat the whole pixmap as updated.
                update_id.unwrap_or(0),
                placement.origin_x as i16,
                placement.origin_y as i16,
                0, // target_crtc: None -- let the server pick
                0, // wait_fence: None
                0, // idle_fence: None
                // PresentOptionCopy. Without it the server is free to FLIP the
                // pixmap to scanout, which makes it the live front buffer for
                // as long as it stays on screen. The pixmap is only reported
                // idle (PresentIdleNotify, selected in `open`) once the server
                // is done with it, and a flipped one stays busy indefinitely;
                // the ring would be starved of buffers.
                //
                // Copying costs a blit per frame but makes the buffer ours
                // again as soon as the copy is done. `commands.rs` holds the
                // frame until that notify (or its watchdog) before releasing.
                present::Option::COPY.into(),
                0, // target_msc
                0, // divisor
                0, // remainder: present as soon as possible
                &[],
            )
            .map_err(|e| WindowError::X11(format!("present_pixmap: {e}")))?;

        self.conn
            .flush()
            .map_err(|e| WindowError::X11(format!("flush after present: {e}")))?;
        self.chain.sent(frame.frame_id, self.next_serial, covered);
        Ok(())
    }

    fn poll_events(&mut self) -> Result<Vec<WindowEvent>, WindowError> {
        while let Some(event) = self
            .conn
            .poll_for_event()
            .map_err(|e| WindowError::X11(format!("polling for events: {e}")))?
        {
            match event {
                Event::PresentCompleteNotify(ev) => {
                    // Before the timing lookup: that map is diagnostic and is
                    // cleared when it grows, which must not strand the chain.
                    let skipped = ev.mode == present::CompleteMode::SKIP;
                    self.chain.on_complete(ev.serial, skipped);
                    if let Some(timing) = monotonic_now_us().and_then(|now| {
                        self.present_timing
                            .on_complete(ev.ust, ev.msc, skipped, now)
                    }) {
                        self.latest_presentation = Some(timing);
                    }
                    if let Some(sent) = self.present_sent.remove(&ev.serial) {
                        let complete_us = std::time::Instant::now()
                            .saturating_duration_since(sent)
                            .as_micros() as u64;
                        tracing::debug!(
                            serial = ev.serial,
                            complete_us,
                            mode = ?ev.mode,
                            msc = ev.msc,
                            "present complete"
                        );
                    }
                }
                Event::PresentIdleNotify(ev) => {
                    // The server is done reading the pixmap for this present.
                    // Only now is the export buffer ours to overwrite.
                    if let Some(frame_id) = self.presented.remove(&ev.serial) {
                        self.idle_frames.push(frame_id);
                    }
                }
                // Without a compositor the server discards the window's
                // contents when it is uncovered; only a whole-pixmap present
                // repaints that.
                Event::Expose(ev) if ev.window == self.window => {
                    self.chain.invalidate();
                    // The last event of a burst: ask for a republish. A delta
                    // already in flight only repaints its own damage, and on
                    // a static remote screen nothing else would follow.
                    if ev.count == 0 {
                        self.events.push(WindowEvent::Exposed);
                    }
                }
                Event::KeyPress(ev) => {
                    let keycode = xkb::Keycode::from(ev.detail);
                    let keysym = self.xkb_state.key_get_syms(keycode).first().copied();
                    self.xkb_state.update_key(keycode, xkb::KeyDirection::Down);
                    if let Some(sym) = keysym {
                        self.events.push(WindowEvent::Key {
                            keysym: sym.raw(),
                            down: true,
                        });
                    }
                }
                Event::KeyRelease(ev) => {
                    let keycode = xkb::Keycode::from(ev.detail);
                    let keysym = self.xkb_state.key_get_syms(keycode).first().copied();
                    self.xkb_state.update_key(keycode, xkb::KeyDirection::Up);
                    if let Some(sym) = keysym {
                        self.events.push(WindowEvent::Key {
                            keysym: sym.raw(),
                            down: false,
                        });
                    }
                }
                // Keyboard focus left, including to a window manager's
                // grab for one of its shortcuts. The releases of keys held
                // now go elsewhere; `FocusLost` has the loop release them on
                // the remote. `Inferior` (focus moved into a child; this
                // window has none) and `Pointer` (sent to the window under
                // the pointer while focus is elsewhere) do not take the
                // keyboard from us.
                Event::FocusOut(ev)
                    if !matches!(
                        ev.detail,
                        xproto::NotifyDetail::INFERIOR | xproto::NotifyDetail::POINTER
                    ) =>
                {
                    self.events.push(WindowEvent::FocusLost);
                }
                // Back in focus: whatever was released or pressed meanwhile
                // happened in another window, so re-read the modifier state
                // rather than keep the one tracked from our own events. A
                // stale Shift would otherwise turn every letter uppercase.
                Event::FocusIn(_) => {
                    let keymap = self.xkb_state.get_keymap();
                    self.xkb_state =
                        xkb::x11::state_new_from_device(&keymap, &self.conn, self.xkb_device_id);
                }
                Event::ButtonPress(ev) => match classify_button(ev.detail) {
                    ButtonKind::Click(button) => self.events.push(WindowEvent::PointerButton {
                        x: i32::from(ev.event_x),
                        y: i32::from(ev.event_y),
                        button,
                        down: true,
                    }),
                    ButtonKind::Scroll { dx, dy } => {
                        self.events.push(WindowEvent::Wheel { dx, dy })
                    }
                },
                Event::ButtonRelease(ev) => {
                    // Scroll "buttons" arrive as an immediate press/release
                    // pair per notch; the Wheel event was already emitted
                    // on the press half, so the release half is dropped
                    // here rather than double-firing it.
                    if let ButtonKind::Click(button) = classify_button(ev.detail) {
                        self.events.push(WindowEvent::PointerButton {
                            x: i32::from(ev.event_x),
                            y: i32::from(ev.event_y),
                            button,
                            down: false,
                        });
                    }
                }
                Event::MotionNotify(ev) => {
                    self.events.push(WindowEvent::PointerMotion {
                        x: i32::from(ev.event_x),
                        y: i32::from(ev.event_y),
                    });
                }
                Event::ConfigureNotify(ev) if ev.window == self.window => {
                    let new_width = u32::from(ev.width);
                    let new_height = u32::from(ev.height);
                    let changed = new_width != self.width || new_height != self.height;
                    self.width = new_width;
                    self.height = new_height;
                    if changed {
                        self.clear_window()?;
                        self.events.push(WindowEvent::Resized {
                            width: new_width,
                            height: new_height,
                        });
                    }
                }
                Event::ClientMessage(ev) => {
                    let data = ev.data.as_data32();
                    if ev.format == 32
                        && ev.window == self.window
                        && data[0] == self.atoms.WM_DELETE_WINDOW
                    {
                        self.events.push(WindowEvent::CloseRequested);
                    }
                }
                Event::Error(err) => {
                    tracing::warn!(?err, "X server reported a protocol error");
                }
                _ => {}
            }
        }

        self.conn
            .flush()
            .map_err(|e| WindowError::X11(format!("flush: {e}")))?;

        Ok(std::mem::take(&mut self.events))
    }

    fn minimize(&mut self) -> Result<(), WindowError> {
        // ICCCM iconify: a `WM_CHANGE_STATE` client message to the root
        // window, since a client cannot unmap its own window and expect
        // the WM to treat that as an iconify (it would look like a
        // withdrawal instead).
        let event = xproto::ClientMessageEvent::new(
            32,
            self.window,
            self.atoms.WM_CHANGE_STATE,
            [ICCCM_ICONIC_STATE, 0, 0, 0, 0],
        );
        self.conn
            .send_event(
                false,
                self.root,
                xproto::EventMask::SUBSTRUCTURE_NOTIFY | xproto::EventMask::SUBSTRUCTURE_REDIRECT,
                event,
            )
            .map_err(|e| WindowError::X11(format!("WM_CHANGE_STATE client message: {e}")))?;
        self.conn
            .flush()
            .map_err(|e| WindowError::X11(format!("flush after minimize: {e}")))?;
        Ok(())
    }

    fn output_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn event_fd(&self) -> RawFd {
        use std::os::fd::AsRawFd;
        self.conn.as_raw_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 60 Hz on CLOCK_MONOTONIC, an hour after boot.
    const NOW_US: u64 = 3_600_000_000;
    const R60_US: u64 = 16_667;

    #[test]
    fn present_timing_needs_two_shown_completions_then_reports_the_refresh() {
        let mut t = PresentTiming::default();
        assert_eq!(
            t.on_complete(NOW_US, 1000, false, NOW_US),
            None,
            "one is no rate"
        );
        let ust = NOW_US + 3 * R60_US;
        assert_eq!(
            t.on_complete(ust, 1003, false, ust),
            Some((ust * 1000, 16_667_000))
        );
        // A long idle gap measures the same rate.
        let later = ust + 600 * R60_US;
        assert_eq!(
            t.on_complete(later, 1603, false, later),
            Some((later * 1000, 16_667_000))
        );
    }

    /// A timer-driven CRTC (Xvfb measured: 16.15 to 17.15 ms a vblank, a
    /// 16.67 ms mean) must not hand the library one vblank's jitter: over a
    /// long baseline the refresh converges on the mean.
    #[test]
    fn present_timing_averages_vblank_jitter_out() {
        let mut t = PresentTiming::default();
        let mut out = None;
        for i in 0..120u64 {
            // Alternately on time and 500 us late, around 60 Hz.
            let ust = NOW_US + i * R60_US + if i % 2 == 0 { 0 } else { 500 };
            out = t.on_complete(ust, 5000 + i, false, ust);
        }
        let (_, refresh) = out.expect("measured");
        assert!(
            refresh.abs_diff(16_667_000) < 20_000,
            "{refresh} ns after 120 vblanks"
        );
    }

    /// A change of mode restarts the measurement at once instead of being
    /// averaged into the old rate.
    #[test]
    fn present_timing_follows_a_mode_change() {
        let mut t = PresentTiming::default();
        let mut ust = NOW_US;
        for i in 0..60u64 {
            ust = NOW_US + i * R60_US;
            t.on_complete(ust, i, false, ust);
        }
        // Now 50 Hz.
        let next = ust + 20_000;
        let (_, refresh) = t.on_complete(next, 60, false, next).expect("measured");
        assert_eq!(refresh, 20_000_000);
        let after = next + 20_000;
        let (_, refresh) = t.on_complete(after, 61, false, after).expect("measured");
        assert_eq!(refresh, 20_000_000);
    }

    #[test]
    fn present_timing_ignores_what_was_not_shown_or_not_on_the_monotonic_clock() {
        let mut t = PresentTiming::default();
        t.on_complete(NOW_US, 1000, false, NOW_US);
        // A skipped present was never on screen.
        assert_eq!(t.on_complete(NOW_US + R60_US, 1001, true, NOW_US), None);
        // Same vblank, or the counter went back (another CRTC): no measure...
        assert_eq!(t.on_complete(NOW_US + R60_US, 1000, false, NOW_US), None);
        assert_eq!(t.on_complete(NOW_US + 2 * R60_US, 10, false, NOW_US), None);
        // ...and the next one measures from there.
        assert_eq!(
            t.on_complete(NOW_US + 3 * R60_US, 11, false, NOW_US),
            Some(((NOW_US + 3 * R60_US) * 1000, 16_667_000))
        );
        // A wall-clock ust (a server without CLOCK_MONOTONIC) is refused, and
        // so is the next completion measured against it.
        let wall_us = 1_765_000_000_000_000;
        assert_eq!(t.on_complete(wall_us, 12, false, NOW_US), None);
        assert_eq!(t.on_complete(NOW_US + 4 * R60_US, 13, false, NOW_US), None);
        assert!(
            t.on_complete(NOW_US + 5 * R60_US, 14, false, NOW_US)
                .is_some()
        );
        // No ust at all.
        assert_eq!(t.on_complete(0, 15, false, NOW_US), None);
    }

    fn px(x: u32, y: u32, w: u32, h: u32) -> Rect {
        Rect { x, y, w, h }
    }

    /// `xproto::Rectangle` has no `PartialEq`; compare as tuples.
    fn flat(r: Option<Vec<xproto::Rectangle>>) -> Option<Vec<(i16, i16, u16, u16)>> {
        r.map(|v| v.iter().map(|r| (r.x, r.y, r.width, r.height)).collect())
    }

    #[test]
    fn only_argb8888_frames_are_imported() {
        assert!(check_dri3_format(0x3432_5241).is_ok());
        // `DRM_FORMAT_ABGR8888`: what the export produced before it moved to BGRA.
        assert!(check_dri3_format(0x3432_4241).is_err());
        assert!(check_dri3_format(0).is_err());
    }

    #[test]
    fn update_rects_keep_pixmap_relative_coordinates() {
        // Present's update area is relative to the pixmap; translating by the
        // placement origin would damage the wrong part of the window.
        let got = flat(update_rects(&[px(32, 64, 32, 32)], 1920, 1080));
        assert_eq!(got, Some(vec![(32, 64, 32, 32)]));
    }

    #[test]
    fn update_rects_clip_to_the_pixmap_and_drop_empty_rects() {
        let got = flat(update_rects(
            &[px(1900, 1070, 64, 64), px(10, 10, 0, 5), px(2000, 0, 8, 8)],
            1920,
            1080,
        ));
        assert_eq!(got, Some(vec![(1900, 1070, 20, 10)]));
    }

    #[test]
    fn update_rects_report_nothing_changed_as_empty_not_everything() {
        assert_eq!(flat(update_rects(&[], 1920, 1080)), Some(vec![]));
    }

    #[test]
    fn update_rects_covering_the_whole_pixmap_mean_none() {
        assert_eq!(
            flat(update_rects(&[px(0, 0, 1920, 1080)], 1920, 1080)),
            None
        );
        // Over-covering after the clip is still everything.
        assert_eq!(
            flat(update_rects(&[px(0, 0, 2048, 2048)], 1920, 1080)),
            None
        );
    }

    #[test]
    fn update_rects_give_up_on_fragmented_damage() {
        let many: Vec<Rect> = (0..=MAX_UPDATE_RECTS as u32)
            .map(|i| px(i * 4, 0, 2, 2))
            .collect();
        assert_eq!(flat(update_rects(&many, 1920, 1080)), None);
        assert!(update_rects(&many[..MAX_UPDATE_RECTS], 1920, 1080).is_some());
    }

    fn since(frame_id: u32, x: u32) -> SincePrevious {
        SincePrevious {
            frame_id,
            damage: vec![px(x, 0, 32, 32)],
        }
    }

    #[test]
    fn chain_uses_damage_only_when_the_window_shows_the_previous_frame() {
        let mut chain = PresentChain::default();
        // Nothing presented yet.
        assert_eq!(chain.damage(Some(&since(7, 0))), None);
        chain.sent(7, 1, None);
        chain.on_complete(1, false);
        assert_eq!(
            chain.damage(Some(&since(7, 0))),
            Some(vec![px(0, 0, 32, 32)])
        );
        // A frame was skipped, so the window shows an older one.
        assert_eq!(chain.damage(Some(&since(8, 0))), None);
        // No delta from the ring.
        assert_eq!(chain.damage(None), None);
    }

    #[test]
    fn chain_breaks_on_invalidate_placement_and_new_pixmap() {
        let sp = since(3, 0);
        let shown = || {
            let mut c = PresentChain::default();
            c.sent(3, 1, None);
            c.on_complete(1, false);
            c
        };
        let mut c = shown();
        c.invalidate();
        assert_eq!(c.damage(Some(&sp)), None, "expose/failure/clear");
        let mut c = shown();
        c.begin(true, false);
        assert_eq!(c.damage(Some(&sp)), None, "placement changed");
        let mut c = shown();
        c.begin(false, true);
        assert_eq!(c.damage(Some(&sp)), None, "fresh pixmap");
        let mut c = shown();
        c.begin(false, false);
        assert!(c.damage(Some(&sp)).is_some(), "nothing changed");
    }

    /// Chain at frame 1 (settled), then frame 2 (x=0) sent as serial 2.
    fn chain_with_2_in_flight() -> PresentChain {
        let mut c = PresentChain::default();
        c.sent(1, 1, None);
        c.on_complete(1, false);
        c.sent(2, 2, Some(vec![px(0, 0, 32, 32)]));
        c
    }

    #[test]
    fn a_skipped_present_leaves_its_damage_owed_to_the_next() {
        let mut c = chain_with_2_in_flight();
        // Skipped, and nothing newer yet: still owed.
        c.on_complete(2, true);
        let owed = c.damage(Some(&since(2, 64))).expect("chain intact");
        assert!(owed.contains(&px(0, 0, 32, 32)), "skipped damage dropped");
        assert!(owed.contains(&px(64, 0, 32, 32)));
        c.sent(3, 3, Some(owed));
        // The successor ran: the skipped entry is settled with it.
        c.on_complete(3, false);
        assert_eq!(c.unconfirmed.len(), 0);
        assert_eq!(
            c.damage(Some(&since(3, 96))),
            Some(vec![px(96, 0, 32, 32)]),
            "settled presents are not owed again"
        );
    }

    #[test]
    fn an_executed_present_settles_itself() {
        let mut c = chain_with_2_in_flight();
        assert!(
            c.damage(Some(&since(2, 64)))
                .unwrap()
                .contains(&px(0, 0, 32, 32))
        );
        c.on_complete(2, false);
        assert_eq!(c.damage(Some(&since(2, 64))), Some(vec![px(64, 0, 32, 32)]));
    }

    #[test]
    fn an_out_of_order_completion_does_not_settle_an_older_present() {
        let mut c = chain_with_2_in_flight();
        let owed = c.damage(Some(&since(2, 64))).unwrap();
        c.sent(3, 3, Some(owed));
        // 3 runs while 2 is still queued (another CRTC, a slow vblank).
        c.on_complete(3, false);
        let owed = c.damage(Some(&since(3, 96))).expect("intact");
        assert!(
            owed.contains(&px(0, 0, 32, 32)),
            "2 may still run over newer content and must stay owed: {owed:?}"
        );
        // Once 2 has actually run, everything is settled.
        c.on_complete(2, false);
        assert_eq!(c.unconfirmed.len(), 0);
    }

    #[test]
    fn a_whole_unsettled_present_forces_whole_until_it_completes() {
        let mut c = PresentChain::default();
        c.sent(1, 1, None);
        assert_eq!(c.damage(Some(&since(1, 0))), None);
        c.on_complete(1, false);
        assert!(c.damage(Some(&since(1, 0))).is_some());
    }

    #[test]
    fn ordinary_buttons_classify_as_clicks() {
        assert_eq!(classify_button(1), ButtonKind::Click(1));
        assert_eq!(classify_button(2), ButtonKind::Click(2));
        assert_eq!(classify_button(3), ButtonKind::Click(3));
    }

    #[test]
    fn wheel_buttons_are_not_forwarded_as_clicks() {
        // The specific bug this test exists to catch: silently forwarding
        // button 4 as `PointerButton` looks like "scrolling pastes
        // things" to whoever notices it on the remote end.
        assert_eq!(classify_button(4), ButtonKind::Scroll { dx: 0, dy: -1 });
        assert_eq!(classify_button(5), ButtonKind::Scroll { dx: 0, dy: 1 });
        assert_eq!(classify_button(6), ButtonKind::Scroll { dx: -1, dy: 0 });
        assert_eq!(classify_button(7), ButtonKind::Scroll { dx: 1, dy: 0 });
    }

    #[test]
    fn vertical_and_horizontal_wheel_signs_are_distinct() {
        // Up and left must not collapse to the same delta, nor down and
        // right -- a transposition here is as easy to introduce as the
        // evdev left/right button swap the Wayland backend guards against.
        let up = classify_button(4);
        let down = classify_button(5);
        let left = classify_button(6);
        let right = classify_button(7);
        assert_ne!(up, down);
        assert_ne!(left, right);
        assert_ne!(up, left);
    }

    #[test]
    fn an_unrecognised_button_is_forwarded_not_dropped() {
        // Side/extra/forward/back buttons (8+) have no wheel meaning;
        // unlike the Wayland backend's evdev map (which has no wire
        // representation for them and drops them), X11's button number
        // *is* the wire's button number, so there's no reason to guess
        // and drop here -- forward it and let the remote decide.
        assert_eq!(classify_button(8), ButtonKind::Click(8));
    }

    fn placement(
        origin_x: i32,
        origin_y: i32,
        image_w: u32,
        image_h: u32,
        out_w: u32,
        out_h: u32,
    ) -> Placement {
        Placement {
            origin_x,
            origin_y,
            image_w,
            image_h,
            out_w,
            out_h,
        }
    }

    #[test]
    fn image_smaller_than_output_yields_four_bands() {
        // A 100x100 image centred in a 300x200 output: origin (100, 50).
        let p = placement(100, 50, 100, 100, 300, 200);
        let rects = surround_rects(&p);
        assert_eq!(rects.len(), 4, "{rects:?}");

        let total: u32 = rects.iter().map(|r| r.width as u32 * r.height as u32).sum();
        let covered = p.image_w * p.image_h;
        assert_eq!(
            total + covered,
            p.out_w * p.out_h,
            "bands plus the image must tile the whole output exactly"
        );
    }

    #[test]
    fn image_exactly_filling_output_yields_no_bands() {
        let p = placement(0, 0, 300, 200, 300, 200);
        assert!(surround_rects(&p).is_empty());
    }

    #[test]
    fn image_wider_than_output_pins_to_zero_and_has_no_horizontal_bands() {
        // `Placement::centre` pins origin to 0 and crops when the image
        // exceeds the output on an axis (see geometry.rs); the left/right
        // bands must vanish, not go negative.
        let p = placement(0, 25, 400, 100, 300, 150);
        let rects = surround_rects(&p);
        // No left/right band: nothing to clamp x to 0 or width to
        // out_w - img_right, both would be <= 0.
        for r in &rects {
            assert!(r.x >= 0);
            assert!(r.width as i32 + r.x as i32 <= p.out_w as i32);
        }
        // Only top/bottom bands remain (image fills the full width).
        assert!(rects.iter().all(|r| r.width as u32 == p.out_w));
    }

    #[test]
    fn image_pinned_to_top_left_has_no_top_or_left_band() {
        let p = placement(0, 0, 100, 100, 300, 200);
        let rects = surround_rects(&p);
        assert_eq!(rects.len(), 2, "{rects:?}"); // only bottom + right
        for r in &rects {
            assert!(r.x >= 0 && r.y >= 0);
        }
    }

    #[test]
    fn rect_helper_clamps_negative_dimensions_to_zero() {
        let r = rect(0, 0, -5, -5);
        assert_eq!(r.width, 0);
        assert_eq!(r.height, 0);
    }
}
