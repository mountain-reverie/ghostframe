// SPDX-License-Identifier: MIT OR Apache-2.0
//! The Wayland [`Backend`]: smithay-client-toolkit (SCTK) + wayland-client.
//!
//! A handful of decisions here are load-bearing enough to spell out once,
//! rather than leave implicit in the code below:
//!
//! - **Fullscreen before the first commit.** `WaylandBackend::open` calls
//!   `window.set_fullscreen(None)` before the initial `commit()`, so the
//!   compositor sizes the surface correctly from its very first configure
//!   rather than mapping a windowed surface we would then immediately
//!   resize.
//!
//! - **No composited background.** xdg-shell already requires a
//!   fullscreened surface smaller than the output to be centred by the
//!   compositor, with the remainder filled black -- exactly the
//!   presentation this showcase wants. Adding a subsurface, a background
//!   surface, or `wp_viewporter` would duplicate work the compositor
//!   already does, and create a second source of truth for the offset. We
//!   still compute that offset ourselves via [`Placement`] (in the
//!   caller, not here), because input must be mapped back to the remote
//!   image and the compositor never tells us where it decided to put the
//!   surface.
//!
//! - **One `wl_buffer` per `buffer_id`, cached.** The library recycles a
//!   small fixed set of export buffers (3 by default); re-importing a
//!   dmabuf every frame would be pure waste and would show up as jitter.
//!   `AppData::buffer_for` only imports when a `buffer_id` is new or its
//!   dimensions/modifier changed (e.g. across a resize).
//!
//! - **Keysyms need no translation.** SCTK yields `xkeysym::Keysym`
//!   (re-exported here as `Keysym`); `.raw()` is exactly the X11 keysym
//!   the ghostframe wire carries. This is the one place the native client
//!   is simpler than the browser client, which has to translate from
//!   `KeyboardEvent.code`.
//!
//! - **Pointer buttons are remapped.** SCTK reports Linux evdev button
//!   codes (`BTN_LEFT` = 0x110, ...); the wire expects X11-style button
//!   numbers (1 = left, 2 = middle, 3 = right). See
//!   `map_evdev_button` and its test -- transposing left and right here
//!   is easy to introduce and maddening for a user to notice.

use std::collections::HashMap;
use std::num::NonZeroU32;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};

use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState};
use smithay_client_toolkit::dmabuf::{DmabufFeedback, DmabufHandler, DmabufState};
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::reexports::protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1,
};
use smithay_client_toolkit::reexports::protocols::wp::presentation_time::client::{
    wp_presentation, wp_presentation_feedback,
};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::seat::keyboard::{KeyEvent, KeyboardHandler, Keysym};
use smithay_client_toolkit::seat::pointer::{
    self, AxisScroll, PointerEvent, PointerEventKind, PointerHandler,
};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::xdg::XdgShell;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::{delegate_dispatch2, delegate_registry, registry_handlers};

use wayland_client::backend::WaylandError;
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{
    wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_seat, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};

use ghostframe_client_native::PublishedFrame;

use crate::geometry::Placement;
use crate::window::{Backend, WindowError, WindowEvent};

/// `DRM_FORMAT_ARGB8888` (fourcc `'AR24'`, i.e. `0x34325241`), what
/// `ghostframe-client-gpu`'s export produces. The import takes
/// `PublishedFrame::drm_format` from the frame itself; this copy only documents
/// the value and is checked against its definition by the test below. What
/// holds the export to it is `frame_format_is_argb8888` in
/// `ghostframe-client-gpu/tests/gpu_export.rs` (a GPU test, local only).
///
/// It was `ABGR8888` until the export moved to BGRA. Wayland takes an explicit
/// fourcc and so was correct either way; X11/DRI3 does not -- it infers the
/// layout from depth and bpp through Mesa's fixed table, and no depth means
/// RGBA, so an RGBA export rendered with red and blue exchanged.
#[cfg(test)]
const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;

/// One cached `wl_buffer` import for a ring `buffer_id`, plus enough of the
/// `PublishedFrame` it was built from to tell whether a later frame with
/// the same `buffer_id` still matches it (a resize reuses buffer ids with
/// new dimensions).
struct CachedBuffer {
    wl_buffer: wl_buffer::WlBuffer,
    width: u32,
    height: u32,
    modifier: u64,
}

/// Which frame each `wl_buffer` holds for the compositor, so a frame is handed
/// back to the export ring only on that buffer's `wl_buffer.release`.
///
/// Handing it back when `present` returns (as this backend once did) let the
/// ring pick the buffer the compositor was still showing for the next publish:
/// the blit could tear the picture, and the same `wl_buffer` was attached to
/// commit after commit (#529).
#[derive(Debug, Default)]
struct ReleaseTracker {
    /// `buffer_id` -> the frame attached in it, not yet released.
    held: HashMap<u32, u32>,
    /// Frames to hand back, drained by `take_idle_frames`.
    idle: Vec<u32>,
}

impl ReleaseTracker {
    fn attached(&mut self, buffer_id: u32, frame_id: u32) {
        // Attached again before its release. The ring does not republish into
        // a buffer it has not been given back, so this is a frame the loop's
        // watchdog already released; one `release` will cover both attaches,
        // and handing the old id back again is ignored by the loop.
        if let Some(prev) = self.held.insert(buffer_id, frame_id) {
            self.idle.push(prev);
        }
    }

    /// The compositor released `buffer_id`, or its `wl_buffer` was destroyed
    /// (no release will come for it then).
    fn released(&mut self, buffer_id: u32) {
        if let Some(frame_id) = self.held.remove(&buffer_id) {
            self.idle.push(frame_id);
        }
    }

    /// A frame that was never attached, so nothing holds it.
    fn not_attached(&mut self, frame_id: u32) {
        self.idle.push(frame_id);
    }

    fn take_idle(&mut self) -> Vec<u32> {
        std::mem::take(&mut self.idle)
    }
}

/// evdev button codes (from `linux/input-event-codes.h`, re-exported as
/// constants by SCTK's `seat::pointer` module) to the X11-style button
/// numbers the ghostframe wire uses: 1 = left, 2 = middle, 3 = right.
/// Anything else (side/extra/forward/back buttons) is reported as `None`
/// and dropped rather than guessed at.
fn map_evdev_button(evdev: u32) -> Option<u8> {
    match evdev {
        pointer::BTN_LEFT => Some(1),
        pointer::BTN_MIDDLE => Some(2),
        pointer::BTN_RIGHT => Some(3),
        _ => None,
    }
}

/// Import `frame`'s dmabuf as a new `wl_buffer`, one `add` per plane.
fn import_dmabuf(
    dmabuf_state: &DmabufState,
    frame: &PublishedFrame,
    qh: &QueueHandle<AppData>,
) -> Result<wl_buffer::WlBuffer, WindowError> {
    let params = dmabuf_state
        .create_params(qh)
        .map_err(|e| WindowError::Wayland(format!("zwp_linux_buffer_params_v1: {e}")))?;

    // SAFETY: `frame.fd` is a valid, open dmabuf fd owned by the library's
    // `ExportedImage` for as long as this `buffer_id` stays live in the
    // export ring (see `PublishedFrame::fd`'s doc: "do not close it").
    // `BorrowedFd` never closes the fd; `params.add` only reads it to
    // build a Wayland request.
    let fd = unsafe { BorrowedFd::borrow_raw(frame.fd) };

    for (i, plane) in frame.planes.iter().enumerate() {
        let offset: u32 = plane.offset.try_into().map_err(|_| {
            WindowError::Wayland(format!(
                "plane {i} offset {} does not fit in the protocol's u32",
                plane.offset
            ))
        })?;
        let stride: u32 = plane.stride.try_into().map_err(|_| {
            WindowError::Wayland(format!(
                "plane {i} stride {} does not fit in the protocol's u32",
                plane.stride
            ))
        })?;
        // `DmabufParams::add` splits `frame.modifier` into the hi/lo u32
        // halves the wire protocol wants; SCTK 0.21 does that internally,
        // so there is no manual bit-splitting to get wrong here.
        params.add(fd, i as u32, offset, stride, frame.modifier);
    }

    let (buffer, _params_proxy) = params.create_immed(
        frame.width as i32,
        frame.height as i32,
        frame.drm_format,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
    );
    Ok(buffer)
}

/// State passed to every SCTK/wayland-client callback. Not `pub`: only
/// [`WaylandBackend`] (this module's [`Backend`] impl) touches it.
struct AppData {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    dmabuf_state: DmabufState,
    window: Window,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    /// The surface size the compositor last configured us to, i.e. the
    /// fullscreen output's size (or a sub-region of it under tiling). This
    /// is `output_size()`, not the remote image's resolution.
    width: u32,
    height: u32,
    /// Set on the first `configure`. `open()` blocks until this is true,
    /// since the protocol forbids attaching a buffer before it and we
    /// don't know the real surface size until then.
    configured: bool,
    /// Drained by `poll_events`.
    events: Vec<WindowEvent>,
    /// The fraction of a wheel notch each axis has scrolled but not yet
    /// sent (see [`notches`]).
    wheel: WheelAccum,
    buffers: HashMap<u32, CachedBuffer>,
    /// Which frames the compositor still holds; see [`ReleaseTracker`].
    releases: ReleaseTracker,
    /// Whether any buffer has been committed to the surface yet.
    has_content: bool,
    feedback: Option<DmabufFeedback>,
    /// `wp_presentation`, when the compositor offers it: every present asks
    /// for feedback, and the library's frame clock latches to it.
    presentation: Option<wp_presentation::WpPresentation>,
    /// The clock the compositor's presentation times are on (`clock_id`).
    presentation_clock: Option<u32>,
    /// The newest presented frame not yet handed to the library:
    /// (`CLOCK_MONOTONIC` nanoseconds, refresh nanoseconds).
    presented: Option<(u64, u32)>,
}

impl AppData {
    /// The cached `wl_buffer` for `frame.buffer_id`, importing (or
    /// re-importing, if the buffer's shape changed under a resize) only
    /// when necessary.
    fn buffer_for(
        &mut self,
        frame: &PublishedFrame,
        qh: &QueueHandle<AppData>,
    ) -> Result<wl_buffer::WlBuffer, WindowError> {
        if let Some(cached) = self.buffers.get(&frame.buffer_id)
            && cached.width == frame.width
            && cached.height == frame.height
            && cached.modifier == frame.modifier
        {
            return Ok(cached.wl_buffer.clone());
        }

        let wl_buffer = import_dmabuf(&self.dmabuf_state, frame, qh)?;
        let out = wl_buffer.clone();
        let stale = self.buffers.insert(
            frame.buffer_id,
            CachedBuffer {
                wl_buffer,
                width: frame.width,
                height: frame.height,
                modifier: frame.modifier,
            },
        );
        // A `buffer_id` reused with a different shape (a resize) leaves
        // the old wl_buffer with nothing left pointing at it -- destroy it
        // explicitly rather than leaking the compositor-side object.
        if let Some(stale) = stale {
            stale.wl_buffer.destroy();
            self.releases.released(frame.buffer_id);
        }
        Ok(out)
    }
}

/// The Wayland [`Backend`]. Owns the connection, its event queue, and the
/// dispatch state (`AppData`) SCTK's handler traits are implemented on.
pub struct WaylandBackend {
    conn: Connection,
    event_queue: EventQueue<AppData>,
    qh: QueueHandle<AppData>,
    state: AppData,
}

impl WaylandBackend {
    pub(super) fn open(title: &str) -> Result<Self, WindowError> {
        let conn = Connection::connect_to_env()
            .map_err(|e| WindowError::Wayland(format!("connecting to the compositor: {e}")))?;
        let (globals, mut event_queue) = registry_queue_init::<AppData>(&conn)
            .map_err(|e| WindowError::Wayland(format!("enumerating globals: {e}")))?;
        let qh = event_queue.handle();

        let compositor = CompositorState::bind(&globals, &qh)
            .map_err(|e| WindowError::Wayland(format!("wl_compositor: {e}")))?;
        let xdg_shell = XdgShell::bind(&globals, &qh)
            .map_err(|e| WindowError::Wayland(format!("xdg_wm_base: {e}")))?;
        let dmabuf_state = DmabufState::new(&globals, &qh);
        if dmabuf_state.version().is_none() {
            return Err(WindowError::Wayland(
                "compositor does not advertise zwp_linux_dmabuf_v1 v3+".to_string(),
            ));
        }

        // Optional: without it the library paces itself, as before.
        let presentation = globals
            .bind::<wp_presentation::WpPresentation, _, _>(&qh, 1..=2, ())
            .ok();

        let surface = compositor.create_surface(&qh);
        let window = xdg_shell.create_window(surface, WindowDecorations::ServerDefault, &qh);
        window.set_title(title);
        window.set_app_id("io.ghostframe.client");

        // Fullscreen BEFORE the first commit -- see the module doc.
        window.set_fullscreen(None);
        window.commit();

        let mut state = AppData {
            registry_state: RegistryState::new(&globals),
            seat_state: SeatState::new(&globals, &qh),
            output_state: OutputState::new(&globals, &qh),
            dmabuf_state,
            window,
            keyboard: None,
            pointer: None,
            width: 0,
            height: 0,
            configured: false,
            events: Vec::new(),
            wheel: WheelAccum::default(),
            buffers: HashMap::new(),
            releases: ReleaseTracker::default(),
            has_content: false,
            feedback: None,
            presentation,
            presentation_clock: None,
            presented: None,
        };

        // Block until the compositor's initial configure: only then do we
        // know the real (fullscreen) surface size, and xdg-shell forbids
        // attaching a buffer before it.
        while !state.configured {
            event_queue.blocking_dispatch(&mut state).map_err(|e| {
                WindowError::Wayland(format!("waiting for the initial configure: {e}"))
            })?;
        }

        // Best-effort: ask for the compositor's preferred dmabuf
        // format/modifier tranches so a caller can read them back via
        // `dmabuf_feedback()` and feed them into `Config::preferred_modifiers`
        // A compositor stuck on protocol version 3 simply
        // never calls back here; `dmabuf_feedback()` then stays `None`,
        // which the caller falls back on `dmabuf_modifiers()` for.
        if let Ok(feedback) = state.dmabuf_state.get_default_feedback(&qh) {
            let _ = feedback;
            let _ = event_queue.roundtrip(&mut state);
        }

        Ok(Self {
            conn,
            event_queue,
            qh,
            state,
        })
    }

    /// The compositor's preferred dmabuf format/modifier tranches, if a
    /// zwp_linux_dmabuf_v1 v4+ compositor has sent them by now. `None`
    /// either means "not sent yet" (call `poll_events` again) or "this
    /// compositor only speaks v3", in which case
    /// [`WaylandBackend::dmabuf_modifiers`] is the fallback.
    pub fn dmabuf_feedback(&self) -> Option<&DmabufFeedback> {
        self.state.feedback.as_ref()
    }

    /// Format/modifier pairs advertised the pre-feedback way (protocol
    /// version 3): the fallback for [`WaylandBackend::dmabuf_feedback`] on
    /// a compositor that never sends feedback at all. Empty on a v4+
    /// compositor, which advertises modifiers exclusively through
    /// feedback instead.
    pub fn dmabuf_modifiers(&self) -> &[smithay_client_toolkit::dmabuf::DmabufFormat] {
        self.state.dmabuf_state.modifiers()
    }
}

impl Backend for WaylandBackend {
    /// Overrides the trait's empty default with the actual list from
    /// [`WaylandBackend::dmabuf_modifiers`] -- the v3 pre-feedback
    /// modifiers, already fetched by the roundtrip in `open`. `connect`
    /// reads this before constructing the `Client`, so a v4+
    /// compositor's async feedback tranches (`dmabuf_feedback`) are
    /// deliberately not awaited here.
    fn preferred_dmabuf_modifiers(&self) -> Vec<u64> {
        self.dmabuf_modifiers().iter().map(|f| f.modifier).collect()
    }

    /// `placement` is accepted to satisfy the trait but unused here:
    /// xdg-shell already centres a fullscreened surface smaller than the
    /// output and fills the remainder black on its own (see the module
    /// doc), so attaching the buffer at surface-local (0,0) produces
    /// exactly that placement with no extra compositing on our part.
    fn present(
        &mut self,
        frame: &PublishedFrame,
        _placement: &Placement,
    ) -> Result<(), WindowError> {
        // No damage means this buffer holds what the surface already shows:
        // `frame.damage` is relative to the buffer's own last contents, which
        // is never newer than the frame on screen. A commit would change
        // nothing, and the compositor would rightly answer its presentation
        // feedback `discarded` (#529). Hand the frame straight back instead.
        if frame.damage.is_empty() && self.state.has_content {
            self.state.releases.not_attached(frame.frame_id);
            return Ok(());
        }
        let buffer = self.state.buffer_for(frame, &self.qh)?;
        let surface = self.state.window.wl_surface();
        surface.attach(Some(&buffer), 0, 0);
        for rect in &frame.damage {
            surface.damage_buffer(rect.x as i32, rect.y as i32, rect.w as i32, rect.h as i32);
        }
        if let Some(p) = &self.state.presentation {
            // One-shot: the object dies with its `presented`/`discarded`.
            p.feedback(surface, &self.qh, ());
        }
        surface.commit();
        self.state
            .releases
            .attached(frame.buffer_id, frame.frame_id);
        self.state.has_content = true;
        self.conn
            .flush()
            .map_err(|e| WindowError::Wayland(format!("flush after present: {e}")))?;
        Ok(())
    }

    fn poll_events(&mut self) -> Result<Vec<WindowEvent>, WindowError> {
        self.event_queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| WindowError::Wayland(format!("dispatch: {e}")))?;

        // Non-blocking by construction: `read()` returns `WouldBlock`
        // rather than parking this thread if the socket had nothing
        // waiting, which is the entire point of a `poll_events` a
        // poll/epoll-driven host loop can call unconditionally.
        if let Some(guard) = self.event_queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(WindowError::Wayland(format!("reading the socket: {e}"))),
            }
        }

        self.event_queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| WindowError::Wayland(format!("dispatch: {e}")))?;

        // Flush anything queued by the dispatch above (e.g. a `wl_buffer`
        // destroy from a stale-cache eviction) or by `present`/`minimize`
        // calls made since the last poll.
        self.conn
            .flush()
            .map_err(|e| WindowError::Wayland(format!("flush: {e}")))?;

        Ok(std::mem::take(&mut self.state.events))
    }

    fn minimize(&mut self) -> Result<(), WindowError> {
        self.state.window.set_minimized();
        self.conn
            .flush()
            .map_err(|e| WindowError::Wayland(format!("flush after minimize: {e}")))?;
        Ok(())
    }

    fn output_size(&self) -> (u32, u32) {
        (self.state.width, self.state.height)
    }

    fn event_fd(&self) -> RawFd {
        self.conn.as_fd().as_raw_fd()
    }

    fn take_presentation(&mut self) -> Option<(u64, u32)> {
        self.state.presented.take()
    }

    /// The compositor reads a dmabuf until it says otherwise
    /// (`wl_buffer.release`), usually after the next commit replaced it.
    fn defers_buffer_release(&self) -> bool {
        true
    }

    fn take_idle_frames(&mut self) -> Vec<u32> {
        self.state.releases.take_idle()
    }
}

impl Dispatch<wp_presentation::WpPresentation, ()> for AppData {
    fn event(
        state: &mut Self,
        _proxy: &wp_presentation::WpPresentation,
        event: wp_presentation::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            state.presentation_clock = Some(clk_id);
        }
    }
}

impl Dispatch<wp_presentation_feedback::WpPresentationFeedback, ()> for AppData {
    fn event(
        state: &mut Self,
        _proxy: &wp_presentation_feedback::WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // `discarded` (the frame was never shown) and `sync_output` say
        // nothing about the display's phase.
        let wp_presentation_feedback::Event::Presented {
            tv_sec_hi,
            tv_sec_lo,
            tv_nsec,
            refresh,
            ..
        } = event
        else {
            return;
        };
        let Some(clock) = state.presentation_clock else {
            return;
        };
        let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
        let Some(ns) = secs
            .checked_mul(1_000_000_000)
            .and_then(|n| n.checked_add(u64::from(tv_nsec)))
        else {
            return;
        };
        if let Some(mono) = to_monotonic(clock, ns) {
            state.presented = Some((mono, refresh));
        }
    }
}

/// A time on the compositor's presentation clock, as `CLOCK_MONOTONIC`
/// nanoseconds: the clock the library takes. Most compositors already use
/// it; another clock is rebased through a reading of both.
fn to_monotonic(clock: u32, ns: u64) -> Option<u64> {
    let monotonic = libc::CLOCK_MONOTONIC as u32;
    if clock == monotonic {
        return Some(ns);
    }
    let read = |id: libc::clockid_t| {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable timespec for the call; an unknown
        // clock id is reported as an error, not undefined behaviour.
        (unsafe { libc::clock_gettime(id, &mut ts) } == 0)
            .then(|| ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64)
    };
    rebase(
        ns,
        read(clock as libc::clockid_t)?,
        read(libc::CLOCK_MONOTONIC)?,
    )
}

/// `ns` on a clock that reads `src_now` when `CLOCK_MONOTONIC` reads `mono_now`.
fn rebase(ns: u64, src_now: u64, mono_now: u64) -> Option<u64> {
    if ns <= src_now {
        mono_now.checked_sub(src_now - ns)
    } else {
        mono_now.checked_add(ns - src_now)
    }
}

impl CompositorHandler for AppData {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_factor: i32,
    ) {
        // The showcase presents 1:1 pixels; scaling is an explicit
        // non-goal (see `geometry` module doc).
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _new_transform: wl_output::Transform,
    ) {
        // Not needed: the showcase never rotates its output.
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _time: u32,
    ) {
        // We never request a frame callback (`present` paces itself off
        // the library's own published frames), so this is never called.
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &wl_surface::WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for AppData {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }

    fn new_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn update_output(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }

    fn output_destroyed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _output: wl_output::WlOutput,
    ) {
    }
}

impl SeatHandler for AppData {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }

    fn new_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {}

    fn new_capability(
        &mut self,
        _conn: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard if self.keyboard.is_none() => {
                match self.seat_state.get_keyboard(qh, &seat, None) {
                    Ok(keyboard) => self.keyboard = Some(keyboard),
                    Err(e) => tracing::warn!(
                        "keyboard capability advertised but get_keyboard failed: {e}"
                    ),
                }
            }
            Capability::Pointer if self.pointer.is_none() => {
                match self.seat_state.get_pointer(qh, &seat) {
                    Ok(pointer) => self.pointer = Some(pointer),
                    Err(e) => {
                        tracing::warn!("pointer capability advertised but get_pointer failed: {e}")
                    }
                }
            }
            _ => {}
        }
    }

    fn remove_capability(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        match capability {
            Capability::Keyboard => {
                if let Some(keyboard) = self.keyboard.take() {
                    keyboard.release();
                }
            }
            Capability::Pointer => {
                if let Some(pointer) = self.pointer.take() {
                    pointer.release();
                }
            }
            _ => {}
        }
    }

    fn remove_seat(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _seat: wl_seat::WlSeat) {
    }
}

impl KeyboardHandler for AppData {
    fn enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
        _raw: &[u32],
        _keysyms: &[Keysym],
    ) {
        // Keys already held when focus arrives are not synthesised as
        // key-down events here; reconciling that against the chord state
        // machine is outside this backend's scope.
    }

    fn leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _surface: &wl_surface::WlSurface,
        _serial: u32,
    ) {
        // Keys held now are released on another surface; the loop releases
        // them on the remote (`HeldKeys`), or they stay down there.
        self.events.push(WindowEvent::FocusLost);
    }

    fn press_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.events.push(WindowEvent::Key {
            keysym: event.keysym.raw(),
            down: true,
        });
    }

    fn repeat_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        // A repeat is another down-edge on the wire; the remote's own
        // input stack handles auto-repeat from there, same as it would
        // for a natively-repeating physical keyboard.
        self.events.push(WindowEvent::Key {
            keysym: event.keysym.raw(),
            down: true,
        });
    }

    fn release_key(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        event: KeyEvent,
    ) {
        self.events.push(WindowEvent::Key {
            keysym: event.keysym.raw(),
            down: false,
        });
    }

    fn update_modifiers(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _keyboard: &wl_keyboard::WlKeyboard,
        _serial: u32,
        _modifiers: smithay_client_toolkit::seat::keyboard::Modifiers,
        _raw_modifiers: smithay_client_toolkit::seat::keyboard::RawModifiers,
        _layout: u32,
    ) {
        // The prefix-chord state machine (`crate::chord`) tracks modifier
        // state itself from the raw keysym stream (`press_key`/
        // `release_key` above), not from this summarised event.
    }
}

impl PointerHandler for AppData {
    fn pointer_frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if event.surface != *self.window.wl_surface() {
                continue;
            }
            let (x, y) = (
                event.position.0.round() as i32,
                event.position.1.round() as i32,
            );
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. } => {}
                PointerEventKind::Motion { .. } => {
                    self.events.push(WindowEvent::PointerMotion { x, y });
                }
                PointerEventKind::Press { button, .. } => match map_evdev_button(button) {
                    Some(button) => self.events.push(WindowEvent::PointerButton {
                        x,
                        y,
                        button,
                        down: true,
                    }),
                    None => tracing::debug!(button, "unmapped pointer button ignored"),
                },
                PointerEventKind::Release { button, .. } => match map_evdev_button(button) {
                    Some(button) => self.events.push(WindowEvent::PointerButton {
                        x,
                        y,
                        button,
                        down: false,
                    }),
                    None => tracing::debug!(button, "unmapped pointer button ignored"),
                },
                PointerEventKind::Axis {
                    horizontal,
                    vertical,
                    ..
                } => {
                    let dx = notches(&mut self.wheel, 0, &horizontal);
                    let dy = notches(&mut self.wheel, 1, &vertical);
                    // A frame that rounds to no whole notch sends nothing:
                    // the remainder waits in `self.wheel` for the next one.
                    if dx != 0 || dy != 0 {
                        self.events.push(WindowEvent::Wheel { dx, dy });
                    }
                }
            }
        }
    }
}

/// Pixels of continuous scrolling (a touchpad) that make one wheel notch.
/// The libinput / mutter convention. A mouse wheel notch is about 10-15 px
/// in `absolute`, so sending `absolute` as notches (as this did) turned one
/// detent into 10-15 wheel clicks on the remote desktop.
const PX_PER_NOTCH: f64 = 10.0;

/// The most notches one event reports. The server clamps again
/// (`MAX_WHEEL_NOTCHES_PER_EVENT` in ghostframe-lib), so this only keeps a
/// pathological compositor event from becoming a wire message of 30 000.
const MAX_NOTCHES_PER_EVENT: i32 = 16;

/// What each scroll axis (0 horizontal, 1 vertical) has scrolled and not yet
/// been sent as a whole notch.
#[derive(Default, Debug)]
struct WheelAccum {
    /// High-resolution units, 120 to a notch.
    v120: [i32; 2],
    /// Pixels of continuous scrolling.
    px: [f64; 2],
}

/// Whole wheel notches (the wire unit: +-1 per detent) for one axis event,
/// keeping the remainder in `acc` for the next.
///
/// Prefers `value120` (a wheel's high-resolution count), then the deprecated
/// `discrete` step count, then `absolute` pixels (a touchpad, which reports
/// neither). A `stop` drops the remainder: the gesture is over, and a stale
/// fraction must not tip the next one into a notch. (A stop frame's own
/// delta, if a compositor sends one, still counts.)
fn notches(acc: &mut WheelAccum, axis: usize, s: &AxisScroll) -> i16 {
    let n = if s.value120 != 0 {
        acc.v120[axis] = acc.v120[axis].saturating_add(s.value120);
        let n = acc.v120[axis] / 120;
        acc.v120[axis] -= n * 120;
        n
    } else if s.discrete != 0 {
        s.discrete
    } else if s.absolute.is_finite() && s.absolute != 0.0 {
        acc.px[axis] += s.absolute;
        let n = (acc.px[axis] / PX_PER_NOTCH).trunc();
        acc.px[axis] -= n * PX_PER_NOTCH;
        // `trunc` of a finite value this large is exact enough; the clamp
        // below bounds what leaves.
        n.clamp(-1e6, 1e6) as i32
    } else {
        0
    };
    if s.stop {
        acc.v120[axis] = 0;
        acc.px[axis] = 0.0;
    }
    n.clamp(-MAX_NOTCHES_PER_EVENT, MAX_NOTCHES_PER_EVENT) as i16
}

impl DmabufHandler for AppData {
    fn dmabuf_state(&mut self) -> &mut DmabufState {
        &mut self.dmabuf_state
    }

    fn dmabuf_feedback(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _proxy: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        feedback: DmabufFeedback,
    ) {
        self.feedback = Some(feedback);
    }

    fn created(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        _buffer: wl_buffer::WlBuffer,
    ) {
        // `create_immed` (what `import_dmabuf` uses) hands back the
        // `wl_buffer` synchronously; this event only fires for the
        // non-immediate `create` request, which this backend never sends.
    }

    fn failed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _params: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
    ) {
        tracing::warn!("compositor rejected a dmabuf buffer import");
    }

    fn released(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        buffer: &wl_buffer::WlBuffer,
    ) {
        // The compositor is done reading this buffer: the frame in it can go
        // back to the export ring. The cache in `AppData::buffers` keeps the
        // `wl_buffer` alive for reuse regardless. A release for a buffer no
        // longer cached (destroyed by a resize) was already accounted for.
        if let Some((&buffer_id, _)) = self.buffers.iter().find(|(_, c)| &c.wl_buffer == buffer) {
            self.releases.released(buffer_id);
        }
    }
}

impl WindowHandler for AppData {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, _window: &Window) {
        self.events.push(WindowEvent::CloseRequested);
    }

    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        // `None` in either axis means "no suggested change", not zero --
        // fall back to the current size, and only floor to 1 on the very
        // first configure (before which `self.width`/`height` are 0 and
        // there is no prior size to keep).
        let new_width = configure
            .new_size
            .0
            .map(NonZeroU32::get)
            .unwrap_or(self.width)
            .max(1);
        let new_height = configure
            .new_size
            .1
            .map(NonZeroU32::get)
            .unwrap_or(self.height)
            .max(1);

        let changed = self.configured && (new_width != self.width || new_height != self.height);
        self.width = new_width;
        self.height = new_height;
        self.configured = true;

        if changed {
            self.events.push(WindowEvent::Resized {
                width: new_width,
                height: new_height,
            });
        }
    }
}

impl ProvidesRegistryState for AppData {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(AppData);
delegate_dispatch2!(AppData);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_goes_back_only_when_its_buffer_is_released() {
        let mut r = ReleaseTracker::default();
        r.attached(0, 10);
        r.attached(1, 11);
        assert!(r.take_idle().is_empty(), "still held by the compositor");
        r.released(0);
        assert_eq!(r.take_idle(), vec![10]);
        assert!(r.take_idle().is_empty(), "reported once");
        r.released(0);
        assert!(r.take_idle().is_empty(), "a second release has no frame");
        r.released(1);
        assert_eq!(r.take_idle(), vec![11]);
    }

    #[test]
    fn a_frame_never_attached_goes_back_at_once() {
        let mut r = ReleaseTracker::default();
        r.attached(0, 10);
        r.not_attached(11);
        assert_eq!(r.take_idle(), vec![11]);
    }

    #[test]
    fn a_buffer_attached_again_hands_back_the_older_frame() {
        let mut r = ReleaseTracker::default();
        r.attached(0, 10);
        r.attached(0, 12);
        assert_eq!(r.take_idle(), vec![10]);
        r.released(0);
        assert_eq!(r.take_idle(), vec![12]);
    }

    #[test]
    fn a_presentation_time_on_another_clock_is_rebased_onto_monotonic() {
        assert_eq!(rebase(900, 1_000, 50_000), Some(49_900));
        assert_eq!(rebase(1_100, 1_000, 50_000), Some(50_100));
        assert_eq!(rebase(0, 1_000, 10), None, "before the monotonic epoch");
        // CLOCK_MONOTONIC itself passes through untouched.
        assert_eq!(to_monotonic(libc::CLOCK_MONOTONIC as u32, 123), Some(123));
    }

    #[test]
    fn left_and_right_are_not_transposed() {
        // The specific bug this test exists to catch: swapping these two
        // is easy to type and invisible until someone right-clicks and
        // gets a left-click on the remote.
        assert_eq!(map_evdev_button(pointer::BTN_LEFT), Some(1));
        assert_eq!(map_evdev_button(pointer::BTN_RIGHT), Some(3));
    }

    #[test]
    fn middle_maps_to_two() {
        assert_eq!(map_evdev_button(pointer::BTN_MIDDLE), Some(2));
    }

    #[test]
    fn an_unrecognised_evdev_code_is_not_guessed_at() {
        assert_eq!(map_evdev_button(pointer::BTN_SIDE), None);
        assert_eq!(map_evdev_button(0xdead), None);
    }

    fn scroll(absolute: f64, discrete: i32, value120: i32, stop: bool) -> AxisScroll {
        AxisScroll {
            absolute,
            discrete,
            value120,
            relative_direction: None,
            stop,
        }
    }

    #[test]
    fn notches_from_value120_keep_the_remainder() {
        let mut acc = WheelAccum::default();
        let s = scroll(0.0, 0, 40, false);
        let got: Vec<i16> = (0..3).map(|_| notches(&mut acc, 1, &s)).collect();
        assert_eq!(got, [0, 0, 1]);
        // Opposite direction: the remainder is signed.
        let s = scroll(0.0, 0, -240, false);
        assert_eq!(notches(&mut acc, 1, &s), -2);
    }

    #[test]
    fn pixel_scroll_becomes_notches() {
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 1, &scroll(25.0, 0, 0, false)), 2);
        assert_eq!(notches(&mut acc, 1, &scroll(5.0, 0, 0, false)), 1);
        // A mouse detent worth ~15 px is one or two notches, not fifteen.
        assert!(notches(&mut acc, 0, &scroll(15.0, 0, 0, false)).abs() <= 2);
    }

    #[test]
    fn discrete_is_the_fallback_when_there_is_no_value120() {
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 1, &scroll(15.0, 1, 0, false)), 1);
        assert_eq!(notches(&mut acc, 1, &scroll(-30.0, -3, 0, false)), -3);
    }

    #[test]
    fn stop_resets_the_remainder() {
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 1, &scroll(8.0, 0, 0, false)), 0);
        assert_eq!(notches(&mut acc, 1, &scroll(0.0, 0, 0, true)), 0);
        // Without the reset this 8 px would have joined the 8 above.
        assert_eq!(notches(&mut acc, 1, &scroll(8.0, 0, 0, false)), 0);
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 1, &scroll(0.0, 0, 90, false)), 0);
        assert_eq!(notches(&mut acc, 1, &scroll(0.0, 0, 0, true)), 0);
        assert_eq!(notches(&mut acc, 1, &scroll(0.0, 0, 90, false)), 0);
    }

    #[test]
    fn a_stop_frames_own_delta_still_counts_and_leaves_no_remainder() {
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 1, &scroll(8.0, 0, 0, false)), 0);
        // 8 + 8 = 16 px: one notch, and the 6 left over is dropped by stop.
        assert_eq!(notches(&mut acc, 1, &scroll(8.0, 0, 0, true)), 1);
        assert_eq!(notches(&mut acc, 1, &scroll(5.0, 0, 0, false)), 0);
        assert_eq!(notches(&mut acc, 1, &scroll(5.0, 0, 0, false)), 1);
    }

    #[test]
    fn the_axes_do_not_share_a_remainder() {
        let mut acc = WheelAccum::default();
        assert_eq!(notches(&mut acc, 0, &scroll(6.0, 0, 0, false)), 0);
        assert_eq!(notches(&mut acc, 1, &scroll(6.0, 0, 0, false)), 0);
    }

    #[test]
    fn a_pathological_scroll_is_capped_and_keeps_its_sign() {
        let mut acc = WheelAccum::default();
        let up = notches(&mut acc, 1, &scroll(-1.0e9, 0, 0, false));
        assert_eq!(up, -(MAX_NOTCHES_PER_EVENT as i16));
        let down = notches(&mut acc, 1, &scroll(f64::INFINITY, 0, 0, false));
        assert_eq!(down, 0, "a non-finite delta is ignored, not saturated");
        let big = notches(&mut acc, 0, &scroll(0.0, i32::MAX, 0, false));
        assert_eq!(big, MAX_NOTCHES_PER_EVENT as i16);
        let big = notches(&mut acc, 0, &scroll(0.0, 0, i32::MAX, false));
        assert_eq!(big, MAX_NOTCHES_PER_EVENT as i16);
    }

    #[test]
    fn drm_format_argb8888_matches_the_fourcc_spec() {
        // fourcc_code('A','R','2','4') per drm_fourcc.h -- see the
        // `DRM_FORMAT_ARGB8888` doc comment for why this is the format
        // the GPU export path always produces.
        let expected = u32::from(b'A')
            | (u32::from(b'R') << 8)
            | (u32::from(b'2') << 16)
            | (u32::from(b'4') << 24);
        assert_eq!(DRM_FORMAT_ARGB8888, expected);
    }
}
