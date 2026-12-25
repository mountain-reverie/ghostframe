// SPDX-License-Identifier: AGPL-3.0-or-later
//! The C API of the server.
//!
//! The Rust `GhostframeServer` is heap-allocated inside an `FfiHandle` that
//! also owns the tokio `Runtime`.  The runtime must outlive the server because
//! `GhostframeServer::new()` spawns a background task (the IoBridge event
//! loop) that runs on that runtime.

mod login;

pub use login::*;

use std::borrow::Cow;
use std::cell::Cell;
use std::ffi::{CStr, CString, c_void};
use std::fmt::Write as _;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};

use tracing::field::{Field, Visit};
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::Registry;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use ghostframe_lib::{
    Content, DisplayController, DisplayError, DmabufFrame, FeedbackKind, FeedbackSink, FrameDamage,
    FrameSubmission, GhostbridgeConfig, GhostframeServer, InputInjector, TileBits, TrySubmitError,
};

/// Bundles a `GhostframeServer` with the tokio `Runtime` that owns its
/// background tasks.  Drop order matters: the server (and its spawned
/// IoBridge task) must be dropped *before* the runtime shuts down.
///
/// Opaque to C callers (cbindgen emits a forward declaration).
/// Rust callers should use `GhostframeServer` directly.
#[doc(hidden)]
pub struct FfiHandle {
    server: GhostframeServer,
    /// Kept alive so the IoBridge task spawned inside `GhostframeServer::new`
    /// continues to run.  Dropped after `server`.
    _rt: tokio::runtime::Runtime,
    /// The embedder's input callbacks, kept for the `release_held` call that
    /// `gf_server_destroy` makes once the runtime is gone.
    input: Option<Arc<dyn InputInjector>>,
    /// Whether an unchanged tick is of use; see `PixelsWanted`.
    pixels_wanted: PixelsWanted,
    /// Set by the library's frame thread once the GPU refused to import a
    /// submitted dmabuf: from then on `gf_server_try_submit_frame` answers
    /// `3` to a dmabuf frame.
    dmabuf_refused: Arc<AtomicBool>,
}

/// Whether the library needs pixels before it can use an unchanged tick.
///
/// It can only when it holds the screen the tick refers to: not before the
/// first frame, not while a new client's first frames repaint everything,
/// not after a frame it dropped. It says so with a
/// [`FeedbackKind::Dropped`] verdict, which is read here on each submission.
/// The verdict of a frame arrives after the call that queued it, so one for
/// an older frame can ask for pixels once more than needed; that costs a
/// frame, never a wrong picture.
struct PixelsWanted(AtomicBool);

impl PixelsWanted {
    /// Nothing was submitted yet: the library holds no screen.
    fn new() -> Self {
        Self(AtomicBool::new(true))
    }

    /// Read the verdicts since the last submission. `true` when the next
    /// submission has to be pixels.
    fn before_tick(&self, verdicts: &FeedbackSink) -> bool {
        let mut seen = Vec::new();
        verdicts.drain_into(&mut seen);
        self.after(&seen)
    }

    /// `before_tick` for verdicts already taken from the library.
    fn after(&self, seen: &[ghostframe_lib::FrameFeedback]) -> bool {
        if seen.iter().any(|v| v.kind == FeedbackKind::Dropped) {
            self.0.store(true, std::sync::atomic::Ordering::Release);
        }
        self.0.load(std::sync::atomic::Ordering::Acquire)
    }

    /// A pixels frame was queued: the verdicts before it are about frames
    /// it replaces.
    fn pixels_queued(&self, verdicts: &FeedbackSink) {
        verdicts.drain_into(&mut Vec::new());
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

/// Opaque pointer returned to C callers.
pub type GfServerHandle = *mut FfiHandle;

/// The tailnet configuration for a C-API embedder. Embedders are daemons:
/// sign-in URLs stay out of their logs, so the join must be non-interactive
/// too, or an unjoined node would wait forever for a URL nobody can read.
fn embedder_config(hostname: String, state_dir: String, control_url: String) -> GhostbridgeConfig {
    GhostbridgeConfig {
        hostname,
        // Never a key: the server joins by interactive sign-in only.
        authkey: String::new(),
        state_dir,
        control_url,
        quiet: false,
        non_interactive: true,
        redact_auth_urls: true,
    }
}

/// Create and start a new GhostframeServer.
/// Returns a handle on success, or null on failure.
///
/// The node must already be joined: sign in first with `gf_login` and an
/// `on_url` callback (interactive), on the same `state_dir`. Sign-in URLs are
/// redacted from the logs, so a `state_dir` that holds no joined node could
/// only wait for a sign-in nobody can see; it fails instead (null).
///
/// There is no auth key: a reusable key can be replayed to register a device
/// that the access rule admits as the owner's. When `TS_AUTHKEY`,
/// `TS_AUTH_KEY` or `TS_CLIENT_SECRET` is set (non-empty) in the process
/// environment this fails (null) and the log names the variable, as
/// `ghostframe-server` does.
///
/// The server has no input injector and no display controller: the client's
/// input and display-mode requests are dropped. Use
/// `gf_server_new_with_options` to receive them.
///
/// # Safety
/// All string pointers must be valid, NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_new(
    hostname: *const c_char,
    state_dir: *const c_char,
    control_url: *const c_char,
) -> GfServerHandle {
    // A panic must not unwind across `extern "C"` (abort on Rust >= 1.81).
    guarded(std::ptr::null_mut(), || {
        // SAFETY: `start_server` needs each string pointer null or a valid,
        // NUL-terminated C string for the call. This function's caller
        // promised all three are valid C strings.
        unsafe {
            start_server(
                "gf_server_new",
                hostname,
                state_dir,
                control_url,
                None,
                None,
            )
        }
    })
}

/// Build the runtime and the server, and box them into a handle. Null on a
/// null string or on any failure; `caller` names the C entry point in the
/// failure reports.
///
/// # Safety
/// The string pointers must each be null or a valid, NUL-terminated C string.
unsafe fn start_server(
    caller: &str,
    hostname: *const c_char,
    state_dir: *const c_char,
    control_url: *const c_char,
    input: Option<Arc<dyn InputInjector>>,
    display: Option<Arc<dyn DisplayController>>,
) -> GfServerHandle {
    if hostname.is_null() || state_dir.is_null() || control_url.is_null() {
        return std::ptr::null_mut();
    }
    // Before anything else is built: a join credential in the environment is
    // refused, not scrubbed and ignored.
    if let Some(var) = ghostframe_lib::config::forbidden_auth_env_in_process() {
        let msg = ghostframe_lib::config::auth_key_refusal(var);
        tracing::error!("{caller} refused: {msg}");
        let _ = writeln!(std::io::stderr(), "{caller} failed: {msg}");
        return std::ptr::null_mut();
    }
    // SAFETY: all three pointers were checked non-null above, and this
    // function's caller promised each is a NUL-terminated C string that stays
    // valid for the whole call (and, as "valid" means for a `CStr`, is not
    // written by another thread meanwhile; the `# Safety` doc does not spell
    // that out). Each string is copied into an owned `String`
    // before this statement ends, so no reference to the caller's memory
    // outlives it.
    let config = unsafe {
        embedder_config(
            CStr::from_ptr(hostname).to_string_lossy().into_owned(),
            CStr::from_ptr(state_dir).to_string_lossy().into_owned(),
            CStr::from_ptr(control_url).to_string_lossy().into_owned(),
        )
    };

    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(_) => return std::ptr::null_mut(),
    };

    let lib_config = match ghostframe_lib::config::LibConfig::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{caller} failed: {e}");
            return std::ptr::null_mut();
        }
    };
    // `capture_fps` stays 0: the embedder submits frames at a rate this
    // call does not learn, so the H.264 encoder is opened for the server
    // default of 30 fps (`TransportConfig::h264_fps`). An embedder that
    // captures at another rate gets a rate off by the ratio.
    match rt.block_on(GhostframeServer::new(
        config,
        ":443",
        lib_config,
        input.clone(),
        display,
    )) {
        Ok(server) => {
            server.feedback().enable();
            Box::into_raw(Box::new(FfiHandle {
                server,
                _rt: rt,
                input,
                pixels_wanted: PixelsWanted::new(),
                dmabuf_refused: Arc::new(AtomicBool::new(false)),
            }))
        }
        Err(e) => {
            // The C contract is a null handle. The reason goes to the
            // journal with its kind, and to stderr too: an embedder may
            // have installed no tracing subscriber.
            tracing::error!(error = %e, kind = e.kind_str(), "{caller} failed");
            eprintln!("{caller} failed: {e}");
            std::ptr::null_mut()
        }
    }
}

/// The input events of the connected client, delivered to the embedder.
/// Every function pointer is required except `release_held`.
///
/// Callbacks run on the library's own threads, never on the thread that
/// called `gf_server_new_with_options`, and may run concurrently with each
/// other and with the display callback: marshal to your own event loop.
/// They must return promptly, must not call back into this library (in
/// particular not `gf_server_destroy`), and must not unwind (no C++
/// exception, no `longjmp`).
#[repr(C)]
pub struct GfInputCallbacks {
    /// Passed back as the first argument of every callback. It must stay
    /// valid until `gf_server_destroy` returns.
    pub user_data: *mut c_void,
    pub pointer_move: Option<unsafe extern "C" fn(user_data: *mut c_void, x: i16, y: i16)>,
    pub pointer_button: Option<
        unsafe extern "C" fn(user_data: *mut c_void, x: i16, y: i16, button: u8, down: bool),
    >,
    /// `dx` and `dy` are in notches, already clamped by the library.
    pub wheel: Option<unsafe extern "C" fn(user_data: *mut c_void, dx: i16, dy: i16)>,
    pub key: Option<unsafe extern "C" fn(user_data: *mut c_void, keysym: u32, down: bool)>,
    /// Optional (may be NULL). Release every key and button the embedder
    /// pressed on the client's behalf and has not released. Called once by
    /// `gf_server_destroy`, after all other callbacks have stopped, on the
    /// thread that called it: the one callback that runs on the caller's
    /// thread.
    pub release_held: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// `GfInputCallbacks` with the stamp of the INPUT message each event came
/// from, so the embedder can say which frame shows an event's effect (the
/// `input_echo` of `GfFrame`). Set through `GfServerOptions::input_stamped`;
/// when it is set it is used instead of `input`. The same threading rules as
/// `GfInputCallbacks` apply.
///
/// `input_stamp` is the client's `client_time_us` of the INPUT message, a u32
/// opaque to the embedder: hand it back, unchanged, in `GfFrame::input_echo`
/// of the frame that first shows the event's effect. One stamp comes from one
/// message; a client's clock wraps after about 71 minutes, so a stamp can
/// repeat, and the library echoes the newest event that carried it.
///
/// The embedder owns the echo of every input it receives through this
/// struct: the library's own guess (the first changed frame after an input)
/// is off for them, so an embedder that never sets `GfFrame::has_input_echo`
/// gets no echo for these inputs. The releases the library makes itself (a
/// key or button it lets go of when a session ends) reach the stamped `key` and `pointer_button` callbacks with
/// `input_stamp` 0: they carry no client event, so they are not echoed, and
/// the embedder should not treat 0 as a stamp to hand back. `release_held` is
/// the separate whole-set release.
///
/// The struct grows by appending fields: set `struct_size` to
/// `sizeof(GfStampedInputCallbacks)` of the header you were built against. A
/// `struct_size` below the first version's size (the end of `release_held`)
/// makes `gf_server_new_with_options` fail.
#[repr(C)]
pub struct GfStampedInputCallbacks {
    /// `sizeof(GfStampedInputCallbacks)` of the caller's header.
    pub struct_size: u32,
    /// Passed back as the first argument of every callback. It must stay
    /// valid until `gf_server_destroy` returns.
    pub user_data: *mut c_void,
    pub pointer_move:
        Option<unsafe extern "C" fn(user_data: *mut c_void, x: i16, y: i16, input_stamp: u32)>,
    pub pointer_button: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            x: i16,
            y: i16,
            button: u8,
            down: bool,
            input_stamp: u32,
        ),
    >,
    /// `dx` and `dy` are in notches, already clamped by the library.
    pub wheel:
        Option<unsafe extern "C" fn(user_data: *mut c_void, dx: i16, dy: i16, input_stamp: u32)>,
    pub key: Option<
        unsafe extern "C" fn(user_data: *mut c_void, keysym: u32, down: bool, input_stamp: u32),
    >,
    /// Optional (may be NULL), as in `GfInputCallbacks`: not an input event,
    /// so it carries no stamp.
    pub release_held: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
}

/// The size of `GfStampedInputCallbacks` in its first version: up to and
/// including `release_held`. Keep it fixed when a field is appended.
const GF_STAMPED_INPUT_V1_SIZE: usize = std::mem::offset_of!(GfStampedInputCallbacks, release_held)
    + size_of::<Option<unsafe extern "C" fn(*mut c_void)>>();

// Appending a field breaks this on purpose: change `==` to `<=` here, and
// read the new field only when `struct_size` reaches past it.
const _: () = assert!(GF_STAMPED_INPUT_V1_SIZE == size_of::<GfStampedInputCallbacks>());

/// The display-mode requests of the connected client, delivered to the
/// embedder. The same threading rules as `GfInputCallbacks` apply.
#[repr(C)]
pub struct GfDisplayCallbacks {
    /// Passed back as the first argument of `set_output`. It must stay valid
    /// until `gf_server_destroy` returns.
    pub user_data: *mut c_void,
    /// The largest output, in pixels. A request above it is clamped, never
    /// rejected. Both must be non-zero.
    pub ceiling_width: u16,
    pub ceiling_height: u16,
    /// Apply a resolution and a scale (1000 is 100 %) together. Returns 0 on
    /// success, non-zero on failure. Requests are debounced, so a resize
    /// drag arrives as a few calls, not one per pixel.
    pub set_output: Option<
        unsafe extern "C" fn(
            user_data: *mut c_void,
            width: u16,
            height: u16,
            scale_milli: u16,
        ) -> i32,
    >,
}

/// Everything `gf_server_new_with_options` takes.
///
/// The struct grows by appending fields. An embedder sets `struct_size` to
/// `sizeof(GfServerOptions)` of the header it was built against, and a newer
/// library accepts that older, smaller struct and reads only the fields
/// `struct_size` covers. A `struct_size` below the first version's size (the
/// end of `display`) is refused.
#[repr(C)]
pub struct GfServerOptions {
    /// `sizeof(GfServerOptions)` of the caller's header.
    pub struct_size: u32,
    /// The three strings follow the rules of `gf_server_new`: non-null,
    /// NUL-terminated.
    pub hostname: *const c_char,
    pub state_dir: *const c_char,
    pub control_url: *const c_char,
    /// NULL: the client's input is dropped.
    pub input: *const GfInputCallbacks,
    /// NULL: the client's display-mode requests are dropped.
    pub display: *const GfDisplayCallbacks,
    /// NULL keeps `input`. Otherwise the client's input goes to these
    /// callbacks, each event with its `input_stamp`, and `input` is not read.
    /// Read only when `struct_size` covers it.
    pub input_stamped: *const GfStampedInputCallbacks,
}

/// The size of `GfServerOptions` in its first version: up to and including
/// `display`. The smallest `struct_size` `gf_server_new_with_options`
/// accepts. Keep it fixed when a field is appended, and read the later
/// fields only when `struct_size` covers them.
const GF_SERVER_OPTIONS_V1_SIZE: usize =
    std::mem::offset_of!(GfServerOptions, display) + size_of::<*const GfDisplayCallbacks>();

// A first-version caller passes `sizeof` of its header, which ends where
// `input_stamped` starts; neither it nor anything after is read below
// `GF_SERVER_OPTIONS_V2_SIZE`.
const _: () = assert!(
    GF_SERVER_OPTIONS_V1_SIZE.next_multiple_of(align_of::<GfServerOptions>())
        <= std::mem::offset_of!(GfServerOptions, input_stamped)
);

/// The size of `GfServerOptions` once it carries `input_stamped`.
const GF_SERVER_OPTIONS_V2_SIZE: usize = std::mem::offset_of!(GfServerOptions, input_stamped)
    + size_of::<*const GfStampedInputCallbacks>();

/// An `InputInjector` that calls the embedder's C callbacks.
struct CInputInjector {
    user_data: *mut c_void,
    pointer_move: unsafe extern "C" fn(*mut c_void, i16, i16),
    pointer_button: unsafe extern "C" fn(*mut c_void, i16, i16, u8, bool),
    wheel: unsafe extern "C" fn(*mut c_void, i16, i16),
    key: unsafe extern "C" fn(*mut c_void, u32, bool),
    release_held: Option<unsafe extern "C" fn(*mut c_void)>,
}

// SAFETY: the embedder accepts this contract by passing the callbacks: they
// may be called from any of the library's threads, concurrently with each
// other, and `user_data` must be usable from all of them until
// `gf_server_destroy` returns. Function pointers are plain code addresses;
// the library never dereferences `user_data` itself.
unsafe impl Send for CInputInjector {}
// SAFETY: as for `Send` above: the callbacks are the embedder's promise to be
// callable concurrently from any library thread, and the struct has no
// interior mutability of its own.
unsafe impl Sync for CInputInjector {}

impl CInputInjector {
    /// Copy the callbacks, or `None` when a required one is NULL.
    fn from_c(c: &GfInputCallbacks) -> Option<Self> {
        Some(Self {
            user_data: c.user_data,
            pointer_move: c.pointer_move?,
            pointer_button: c.pointer_button?,
            wheel: c.wheel?,
            key: c.key?,
            release_held: c.release_held,
        })
    }
}

impl InputInjector for CInputInjector {
    fn pointer_move(&self, x: i16, y: i16) {
        // SAFETY: see the `Send`/`Sync` contract above: `pointer_move` is a
        // non-NULL callback the embedder supplied (`from_c` refuses NULL), and
        // `user_data` stays usable until `gf_server_destroy` returns, which
        // outlives every call the library makes.
        unsafe { (self.pointer_move)(self.user_data, x, y) }
    }

    fn pointer_button(&self, x: i16, y: i16, button: u8, down: bool) {
        // SAFETY: see `pointer_move`.
        unsafe { (self.pointer_button)(self.user_data, x, y, button, down) }
    }

    fn wheel(&self, dx: i16, dy: i16) {
        // SAFETY: see `pointer_move`.
        unsafe { (self.wheel)(self.user_data, dx, dy) }
    }

    fn key(&self, keysym: u32, down: bool) {
        // SAFETY: see `pointer_move`.
        unsafe { (self.key)(self.user_data, keysym, down) }
    }

    fn release_held(&self) {
        if let Some(release_held) = self.release_held {
            // SAFETY: see `pointer_move`; `release_held` is the one optional
            // callback and is only called here when the embedder supplied it,
            // before `gf_server_destroy` returns (`tear_down`).
            unsafe { release_held(self.user_data) }
        }
    }
}

/// An `InputInjector` that calls the embedder's stamped C callbacks. The
/// library only calls the stamped methods; the unstamped ones pass stamp 0.
struct CStampedInputInjector {
    user_data: *mut c_void,
    pointer_move: unsafe extern "C" fn(*mut c_void, i16, i16, u32),
    pointer_button: unsafe extern "C" fn(*mut c_void, i16, i16, u8, bool, u32),
    wheel: unsafe extern "C" fn(*mut c_void, i16, i16, u32),
    key: unsafe extern "C" fn(*mut c_void, u32, bool, u32),
    release_held: Option<unsafe extern "C" fn(*mut c_void)>,
}

// SAFETY: as for `CInputInjector`: passing the callbacks is the embedder's
// promise that they are callable from any library thread, concurrently, with
// `user_data` usable until `gf_server_destroy` returns.
unsafe impl Send for CStampedInputInjector {}
// SAFETY: as for `Send` above; the struct has no interior mutability.
unsafe impl Sync for CStampedInputInjector {}

impl CStampedInputInjector {
    /// Read the callbacks field by field, or `None` when a required one is
    /// NULL or `struct_size` is below the first version's. The caller's
    /// struct may end before this library's does, so no reference to the
    /// whole struct is formed.
    ///
    /// # Safety
    /// `c` must be non-null, aligned, and readable for its own `struct_size`
    /// bytes.
    unsafe fn from_c(c: *const GfStampedInputCallbacks) -> Option<Self> {
        // SAFETY: `struct_size` is the first field; the caller guarantees `c`
        // readable for the bytes it names.
        let n = unsafe { std::ptr::addr_of!((*c).struct_size).read() };
        if usize::try_from(n).map_or(true, |n| n < GF_STAMPED_INPUT_V1_SIZE) {
            return None;
        }
        // SAFETY: `struct_size` covers the first version, which ends after
        // `release_held`: every field read here is inside the readable bytes.
        unsafe {
            Some(Self {
                user_data: std::ptr::addr_of!((*c).user_data).read(),
                pointer_move: std::ptr::addr_of!((*c).pointer_move).read()?,
                pointer_button: std::ptr::addr_of!((*c).pointer_button).read()?,
                wheel: std::ptr::addr_of!((*c).wheel).read()?,
                key: std::ptr::addr_of!((*c).key).read()?,
                release_held: std::ptr::addr_of!((*c).release_held).read(),
            })
        }
    }
}

impl InputInjector for CStampedInputInjector {
    fn names_inputs(&self) -> bool {
        true
    }

    fn pointer_move(&self, x: i16, y: i16) {
        self.pointer_move_stamped(x, y, 0);
    }
    fn pointer_button(&self, x: i16, y: i16, button: u8, down: bool) {
        self.pointer_button_stamped(x, y, button, down, 0);
    }
    fn wheel(&self, dx: i16, dy: i16) {
        self.wheel_stamped(dx, dy, 0);
    }
    fn key(&self, keysym: u32, down: bool) {
        self.key_stamped(keysym, down, 0);
    }

    fn pointer_move_stamped(&self, x: i16, y: i16, stamp: u32) {
        // SAFETY: see the `Send`/`Sync` contract above: a non-NULL callback
        // the embedder supplied, with `user_data` usable until
        // `gf_server_destroy` returns.
        unsafe { (self.pointer_move)(self.user_data, x, y, stamp) }
    }
    fn pointer_button_stamped(&self, x: i16, y: i16, button: u8, down: bool, stamp: u32) {
        // SAFETY: see `pointer_move_stamped`.
        unsafe { (self.pointer_button)(self.user_data, x, y, button, down, stamp) }
    }
    fn wheel_stamped(&self, dx: i16, dy: i16, stamp: u32) {
        // SAFETY: see `pointer_move_stamped`.
        unsafe { (self.wheel)(self.user_data, dx, dy, stamp) }
    }
    fn key_stamped(&self, keysym: u32, down: bool, stamp: u32) {
        // SAFETY: see `pointer_move_stamped`.
        unsafe { (self.key)(self.user_data, keysym, down, stamp) }
    }

    fn release_held(&self) {
        if let Some(release_held) = self.release_held {
            // SAFETY: see `pointer_move_stamped`; called once, from
            // `gf_server_destroy`'s thread, after the callbacks stopped.
            unsafe { release_held(self.user_data) }
        }
    }
}

/// A `DisplayController` that calls the embedder's C callback.
struct CDisplayController {
    user_data: *mut c_void,
    ceiling: (u16, u16),
    set_output: unsafe extern "C" fn(*mut c_void, u16, u16, u16) -> i32,
}

// SAFETY: as for `CInputInjector`: the embedder accepts the same contract by
// passing the display callbacks, and `set_output` is a plain code address.
unsafe impl Send for CDisplayController {}
// SAFETY: as for `Send` above: `GfDisplayCallbacks` says the same threading
// rules as `GfInputCallbacks` apply, so the embedder's callbacks may run
// concurrently with each other, and the struct has no interior mutability of
// its own.
unsafe impl Sync for CDisplayController {}

impl CDisplayController {
    /// Copy the callbacks, or `None` when `set_output` is NULL or a ceiling
    /// edge is zero (every request would clamp to nothing).
    fn from_c(c: &GfDisplayCallbacks) -> Option<Self> {
        if c.ceiling_width == 0 || c.ceiling_height == 0 {
            return None;
        }
        Some(Self {
            user_data: c.user_data,
            ceiling: (c.ceiling_width, c.ceiling_height),
            set_output: c.set_output?,
        })
    }
}

impl DisplayController for CDisplayController {
    fn ceiling(&self) -> (u16, u16) {
        self.ceiling
    }

    fn set_output(&self, width: u16, height: u16, scale_milli: u16) -> Result<(), DisplayError> {
        // SAFETY: see the `Send`/`Sync` contract above: `set_output` is a
        // non-NULL callback the embedder supplied (`from_c` refuses NULL), and
        // `user_data` stays usable until `gf_server_destroy` returns, which
        // outlives every call the library makes. The arguments are plain
        // integers.
        match unsafe { (self.set_output)(self.user_data, width, height, scale_milli) } {
            0 => Ok(()),
            rc => Err(DisplayError(format!("embedder set_output returned {rc}"))),
        }
    }
}

/// What `gf_server_new_with_options` reads out of the caller's struct.
struct ParsedOptions {
    hostname: *const c_char,
    state_dir: *const c_char,
    control_url: *const c_char,
    input: Option<Arc<dyn InputInjector>>,
    display: Option<Arc<dyn DisplayController>>,
}

/// Validate and copy the caller's options; `None` when they are unusable.
/// Reads field by field through raw pointers: the caller's struct may be
/// shorter than this library's `GfServerOptions` (an older header), so no
/// reference to the whole struct may exist.
///
/// # Safety
/// `options` must be non-null and readable for its own `struct_size` bytes;
/// the callback struct pointers it holds must be null or valid.
unsafe fn parse_options(options: *const GfServerOptions) -> Option<ParsedOptions> {
    // SAFETY: the caller promised `options` is non-null and readable for
    // `options->struct_size` bytes. Reading `struct_size` itself also assumes
    // its own four bytes (the first field, at offset 0) are readable and that
    // `options` is aligned as a `GfServerOptions` pointer; the `# Safety` doc
    // spells out neither, and this relies on a C caller passing a real
    // `GfServerOptions` of at least that field. `addr_of!` reads the field
    // without forming a reference to the possibly shorter struct.
    let struct_size = unsafe { std::ptr::addr_of!((*options).struct_size).read() };
    if usize::try_from(struct_size).map_or(true, |n| n < GF_SERVER_OPTIONS_V1_SIZE) {
        return None;
    }
    // SAFETY: `struct_size` was just checked to cover the first version of the
    // struct, up to and including `display`, so `input`, `display` and the
    // three strings are all within the readable bytes. The caller promised the
    // callback struct pointers are null or valid, so `as_ref` yields `None` or
    // a reference to an initialised struct (alignment, and no writes by the
    // caller meanwhile, follow from the C pointer type and from "copied during
    // the call"; the doc does not spell them out). `from_c` copies it, so the
    // reference does not outlive this statement.
    // The stamped callbacks, when this struct covers `input_stamped` and the
    // field is set, replace `input`, which is then not even validated.
    let stamped = if usize::try_from(struct_size).is_ok_and(|n| n >= GF_SERVER_OPTIONS_V2_SIZE) {
        // SAFETY: `struct_size` covers the second version, which ends after
        // `input_stamped`, so the field lies inside the readable bytes.
        unsafe { std::ptr::addr_of!((*options).input_stamped).read() }
    } else {
        std::ptr::null()
    };
    let input = if stamped.is_null() {
        // SAFETY: as for `display` below: the first-version bytes were checked,
        // and the caller promised the callback struct pointer null or valid.
        match unsafe { std::ptr::addr_of!((*options).input).read().as_ref() } {
            None => None,
            Some(c) => Some(Arc::new(CInputInjector::from_c(c)?) as Arc<dyn InputInjector>),
        }
    } else {
        // SAFETY: the caller promised a non-null `input_stamped` is aligned
        // and readable for its own `struct_size` bytes; `from_c` checks that
        // size before reading the callbacks.
        Some(Arc::new(unsafe { CStampedInputInjector::from_c(stamped) }?) as Arc<dyn InputInjector>)
    };
    // SAFETY: as for `input` above.
    let display = match unsafe { std::ptr::addr_of!((*options).display).read().as_ref() } {
        None => None,
        Some(c) => Some(Arc::new(CDisplayController::from_c(c)?) as Arc<dyn DisplayController>),
    };
    // SAFETY: the three string fields lie within the first-version bytes
    // checked above, exactly as for `input`. Only the pointers are read here;
    // the strings are not dereferenced.
    unsafe {
        Some(ParsedOptions {
            hostname: std::ptr::addr_of!((*options).hostname).read(),
            state_dir: std::ptr::addr_of!((*options).state_dir).read(),
            control_url: std::ptr::addr_of!((*options).control_url).read(),
            input,
            display,
        })
    }
}

/// Create and start a new GhostframeServer that hands the client's input and
/// display-mode requests to the embedder. Returns a handle on success, or
/// null on failure. Everything `gf_server_new` says about the strings and the
/// join applies.
///
/// `options->struct_size` must be the `sizeof(GfServerOptions)` of the header
/// the caller was built against. A library with a larger struct than the
/// caller's accepts it and reads only the fields that size covers, so an
/// embedder built against an older header keeps working. It is refused (null)
/// when below the size of the first version, that is when it does not cover
/// `display`.
///
/// Fails (null) when `options` is null, `struct_size` is too small, a string
/// is null, a required callback is NULL (`pointer_move`, `pointer_button`,
/// `wheel` and `key` when `input` is given; `set_output` and non-zero
/// ceilings when `display` is given; the same for `input_stamped` when the
/// struct covers it, and then `input` is ignored), or the server cannot start.
///
/// The option structs are copied during the call; they need not outlive it.
/// Each `user_data` must stay valid until `gf_server_destroy` returns.
///
/// The callbacks run on the library's own threads, never on the calling
/// thread, possibly concurrently with each other. The one exception is
/// `release_held`, run by `gf_server_destroy` on its caller's thread.
/// After `gf_server_destroy` returns no callback is running and none will
/// run.
///
/// # Safety
/// `options` must point to memory readable for `options->struct_size` bytes,
/// whose string and callback struct pointers are valid as described above.
/// `options` and the callback structs it points to must be properly aligned
/// and must not be written by another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_new_with_options(
    options: *const GfServerOptions,
) -> GfServerHandle {
    if options.is_null() {
        return std::ptr::null_mut();
    }
    guarded(std::ptr::null_mut(), || {
        // SAFETY: `options` was checked non-null above, and the caller
        // promised it is readable for `options->struct_size` bytes with valid
        // callback struct pointers, which is `parse_options`'s requirement.
        let Some(parsed) = (unsafe { parse_options(options) }) else {
            return std::ptr::null_mut();
        };
        // SAFETY: the string pointers are the ones the caller put in its
        // options struct, which it promised are valid, NUL-terminated C
        // strings; `start_server` also returns null for a null one.
        unsafe {
            start_server(
                "gf_server_new_with_options",
                parsed.hostname,
                parsed.state_dir,
                parsed.control_url,
                parsed.input,
                parsed.display,
            )
        }
    })
}

/// Submit a frame for tiling and transmission.
/// Returns 0 on success, -1 on failure (including a null argument, or a frame
/// geometry that is zero, larger than 8128 per edge, has a stride below
/// `width * 4`, or spans 4 GiB or more).
///
/// Takes pixels only: a dmabuf (`GfDmabuf`) goes through
/// `gf_server_try_submit_frame`.
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`, and must not be destroyed
/// (`gf_server_destroy`) until this call has returned.
/// `pixels` must be valid for `stride * height` bytes, and must not be
/// written by another thread during the call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_submit_frame(
    handle: GfServerHandle,
    width: u32,
    height: u32,
    stride: u32,
    pixels: *const u8,
    timestamp_us: u32,
) -> i32 {
    if handle.is_null() || pixels.is_null() {
        return -1;
    }
    // SAFETY: `handle` was checked non-null above, and the caller promised it
    // is a valid pointer from `gf_server_new` or `gf_server_new_with_options`
    // (the `# Safety` doc names only the first; both make the same
    // `Box<FfiHandle>`). That has to hold until this call
    // returns, so the caller must not pass it to `gf_server_destroy` meanwhile
    // (the `# Safety` doc says only "valid" and does not spell this out). Only
    // a shared reference is taken, and it does not outlive this call.
    let ffi = unsafe { &*handle };
    guarded(-1, || {
        // SAFETY: `pixels` was checked non-null above, and the caller promised
        // it is valid for `stride * height` bytes, which is the requirement
        // `copy_frame` states. `copy_frame` validates the geometry itself.
        let Some(pixel_data) = (unsafe { copy_frame(pixels, width, height, stride) }) else {
            return -1;
        };

        let frame = FrameSubmission {
            width,
            height,
            stride,
            pixels: pixel_data.into(),
            dmabuf_fd: None,
            timestamp_us,
            content: Content::Pixels,
            damage: FrameDamage::Unknown,
            capture_start_ns: 0,
            capture_done_ns: 0,
            input_echo: None,
        };

        // Use the stored runtime to drive the async send.
        if ffi._rt.block_on(ffi.server.submit_frame(frame)).is_ok() {
            ffi.pixels_wanted.pixels_queued(ffi.server.feedback());
            0
        } else {
            -1
        }
    })
}

/// A rectangle of a frame, in pixels from its top-left corner.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GfRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// A frame given as a dmabuf instead of pixels; see `GfFrame::dmabuf`. The
/// embedder reads nothing back and the call copies nothing: the library
/// imports the buffer on its GPU, on its own threads.
///
/// The buffer is one linear plane of 32-bit pixels in the byte order of
/// `GfFrame::pixels` (`DRM_FORMAT_XRGB8888` or `ARGB8888`) that starts at
/// byte 0 of the descriptor, with the frame's `width`, `height` and
/// `stride`. The descriptor must be at least
/// `(height - 1) * stride + width * 4` bytes.
///
/// From a `gf_server_try_submit_frame` that returned `0` until `release` is
/// called, the embedder must not write the buffer (draw into it, or give it
/// back to a swapchain that will): the library reads it on its own threads
/// during that time. It waits up to 50 ms for rendering that was still in
/// flight when the frame was submitted: it polls the descriptor for the
/// buffer's implicit write fence, so a flush (`glFlush`, or the swap) before
/// the call is enough and no `glFinish` is needed.
///
/// The same buffer may be submitted again before it was released; each call
/// that returned `0` gets its own `release`.
///
/// The struct grows as `GfFrame` does: set `struct_size` to
/// `sizeof(GfDmabuf)`. A smaller value is an error.
#[repr(C)]
pub struct GfDmabuf {
    /// `sizeof(GfDmabuf)` of the caller's header.
    pub struct_size: u32,
    /// The dmabuf. The library duplicates it during the call: the caller
    /// keeps its descriptor and may close it as soon as the call returns.
    pub fd: i32,
    /// Called exactly once for every `gf_server_try_submit_frame` that
    /// returned `0`, when the library will not read the buffer again: the
    /// frame was processed, or dropped, or the server was destroyed. Never
    /// called for a call that returned anything else; the library then keeps
    /// nothing of the frame.
    ///
    /// Runs on any thread: one of the library's or, during
    /// `gf_server_destroy`, the one that called it. Never inside the
    /// `gf_server_try_submit_frame` that queued the frame, but possibly
    /// before that call has returned to its caller. It must return promptly,
    /// must not call back into this library and must not unwind: marshal to
    /// your own event loop. See `gf_server_destroy` for what holds when the
    /// server goes away.
    ///
    /// May be NULL for a buffer the embedder never writes again.
    pub release: Option<unsafe extern "C" fn(user_data: *mut c_void)>,
    /// Passed to `release`. It must stay valid until `release` was called.
    pub user_data: *mut c_void,
}

/// The size of `GfDmabuf` in its first version, and the smallest
/// `struct_size` accepted. Keep it fixed when a field is appended.
const GF_DMABUF_V1_SIZE: usize =
    std::mem::offset_of!(GfDmabuf, user_data) + size_of::<*mut c_void>();

// Appending a field breaks this on purpose: change `==` to `<=` here, and
// read the new field only when `struct_size` reaches past it.
const _: () = assert!(GF_DMABUF_V1_SIZE == size_of::<GfDmabuf>());

/// One frame for `gf_server_try_submit_frame`. The struct grows by appending
/// fields, with the rule of `GfServerOptions`: set `struct_size` to
/// `sizeof(GfFrame)` of the header the caller was built against; a newer
/// library accepts a smaller struct and reads only the fields it covers. A
/// `struct_size` below the first version's size (the end of `timestamp_us`)
/// is refused. Zero the whole struct before filling it: a zero in a field
/// added later means what the library did before the field existed.
#[repr(C)]
pub struct GfFrame {
    /// `sizeof(GfFrame)` of the caller's header.
    pub struct_size: u32,
    pub width: u32,
    pub height: u32,
    /// Bytes per row, at least `width * 4`.
    pub stride: u32,
    /// BGRA pixels, valid for `stride * height` bytes during the call. The
    /// library copies them; they need not outlive it. Ignored, and may be
    /// null, when `dmabuf` is set.
    pub pixels: *const u8,
    pub timestamp_us: u32,
    /// What changed since the last frame the library took (a call that
    /// returned `0`): `damage_count` rectangles, valid during the call. Every
    /// pixel that differs from that frame must lie in one of them; the
    /// library then skips the rest of the picture. Rectangles may overlap and
    /// reach outside the frame. After a call that returned `1`, the next
    /// frame's damage must include the dropped frame's.
    ///
    /// Null means the embedder does not know what changed, and the library
    /// compares the whole frame. Send that whenever in doubt.
    ///
    /// Read, with `damage_count`, only when `struct_size` covers both.
    pub damage: *const GfRect,
    /// Rectangles at `damage`. `0` with a non-null `damage` says the pixels
    /// are those of the last frame taken.
    pub damage_count: u32,
    /// Null: the frame is `pixels`. Otherwise the frame is this dmabuf, of
    /// `width` x `height` pixels at `stride` bytes per row, and `pixels` is
    /// not read. The `GfDmabuf` itself need only be valid during the call.
    /// `damage` is accepted with a dmabuf and not used: the library compares
    /// the whole frame on its GPU.
    ///
    /// Read only when `struct_size` covers it.
    pub dmabuf: *const GfDmabuf,
    /// The `input_stamp` (see `GfStampedInputCallbacks`) of the input event
    /// whose effect this frame is the first to show. Echoed to the client
    /// verbatim in this frame's FRAME_INFO, with `echo_source` 1, in place of
    /// the library's own guess for that input; `stages[0]`, the server's
    /// share of the latency, then runs from the event's injection to this
    /// frame's processing. Ignored when the client did not ask for the echo,
    /// or when the stamp is not one the library delivered. Read, with
    /// `has_input_echo`, only when `struct_size` covers both.
    pub input_echo: u32,
    /// Zero: `input_echo` is not read and the library keeps guessing (the
    /// first changed frame after an input), as before this field existed.
    pub has_input_echo: bool,
}

/// The size of `GfFrame` in its first version: up to and including
/// `timestamp_us`, without the trailing padding. Keep it fixed when a field
/// is appended, and read the later fields only when `struct_size` covers
/// them.
const GF_FRAME_V1_SIZE: usize = std::mem::offset_of!(GfFrame, timestamp_us) + size_of::<u32>();

/// The size of `GfFrame` once it carries `damage` and `damage_count`. A
/// first-version caller passes `sizeof` of its header, trailing padding
/// included, which ends where `damage` starts: neither field is read below
/// this size.
const GF_FRAME_V2_SIZE: usize = std::mem::offset_of!(GfFrame, damage_count) + size_of::<u32>();

const _: () = assert!(
    GF_FRAME_V1_SIZE.next_multiple_of(align_of::<GfFrame>())
        <= std::mem::offset_of!(GfFrame, damage)
);

/// The size of `GfFrame` once it carries `dmabuf`. A second-version caller
/// passes `sizeof` of its header, which ends where `dmabuf` starts: the
/// field is not read below this size.
const GF_FRAME_V3_SIZE: usize =
    std::mem::offset_of!(GfFrame, dmabuf) + size_of::<*const GfDmabuf>();

const _: () = assert!(
    GF_FRAME_V2_SIZE.next_multiple_of(align_of::<GfFrame>())
        <= std::mem::offset_of!(GfFrame, dmabuf)
);

/// The size of `GfFrame` once it carries `input_echo` and `has_input_echo`.
/// A third-version caller passes `sizeof` of its header, which ends where
/// `input_echo` starts: neither field is read below this size.
const GF_FRAME_V4_SIZE: usize = std::mem::offset_of!(GfFrame, has_input_echo) + size_of::<bool>();

const _: () = assert!(
    GF_FRAME_V3_SIZE.next_multiple_of(align_of::<GfFrame>())
        <= std::mem::offset_of!(GfFrame, input_echo)
);

/// More rectangles than any embedder has reason to send; a larger count is
/// taken for a corrupt struct.
const MAX_DAMAGE_RECTS: u32 = 1 << 16;

/// A `GfFrame` that passed validation, read out of the caller's struct.
struct ParsedFrame {
    width: u32,
    height: u32,
    stride: u32,
    pixels: *const u8,
    timestamp_us: u32,
    /// `stride * height`, the bytes `pixels` must be readable for.
    len: usize,
    /// The rectangles of a non-null `damage`, and how many.
    damage: Option<(*const GfRect, usize)>,
    /// The dmabuf of a frame that has one; `pixels` is then not read.
    dmabuf: Option<ParsedDmabuf>,
    /// The input the embedder says this frame shows.
    input_echo: Option<u32>,
}

/// A `GfDmabuf` that passed validation, read out of the caller's struct.
struct ParsedDmabuf {
    /// The caller's descriptor, not negative; borrowed for the call.
    fd: i32,
    release: Option<CRelease>,
}

/// The embedder's `release` and the `user_data` it takes.
struct CRelease {
    release: unsafe extern "C" fn(*mut c_void),
    user_data: *mut c_void,
}

// SAFETY: the embedder accepts this contract by setting `GfDmabuf::release`:
// it is called from any of the library's threads, and `user_data` must be
// usable from them until then. The function pointer is a plain code address;
// the library never dereferences `user_data` itself.
unsafe impl Send for CRelease {}

impl CRelease {
    /// Tell the embedder its buffer is free. Consumes the value: one call.
    fn call(self) {
        // SAFETY: the embedder guarantees `release` callable from any thread
        // with this `user_data` until it was called, and `self` is consumed
        // here, so this is the one call.
        unsafe { (self.release)(self.user_data) };
    }
}

/// Validate the caller's frame; `None` when unusable. Reads field by field:
/// the caller's struct may end before this library's `GfFrame` does, so no
/// reference to the whole struct may exist. Does not read the pixels.
///
/// # Safety
/// `frame` must be non-null and readable for its own `struct_size` bytes,
/// and its `dmabuf`, when `struct_size` covers it and it is not null, aligned
/// for `GfDmabuf` and readable for that struct's own `struct_size` bytes.
unsafe fn parse_frame(frame: *const GfFrame) -> Option<ParsedFrame> {
    // SAFETY: the caller guarantees `frame` is readable for `struct_size`
    // bytes, and that field is the first of the struct.
    let struct_size = unsafe { std::ptr::addr_of!((*frame).struct_size).read() };
    if usize::try_from(struct_size).map_or(true, |n| n < GF_FRAME_V1_SIZE) {
        return None;
    }
    // SAFETY: `struct_size` covers the first version, which ends after
    // `timestamp_us`: every field read here lies inside the bytes the caller
    // guarantees readable. `addr_of!` forms no reference to the whole struct.
    let (width, height, stride, pixels, timestamp_us) = unsafe {
        (
            std::ptr::addr_of!((*frame).width).read(),
            std::ptr::addr_of!((*frame).height).read(),
            std::ptr::addr_of!((*frame).stride).read(),
            std::ptr::addr_of!((*frame).pixels).read(),
            std::ptr::addr_of!((*frame).timestamp_us).read(),
        )
    };
    let dmabuf = if usize::try_from(struct_size).is_ok_and(|n| n >= GF_FRAME_V3_SIZE) {
        // SAFETY: `struct_size` covers the third version, which ends after
        // `dmabuf`, so the field lies inside the bytes the caller guarantees
        // readable.
        unsafe { std::ptr::addr_of!((*frame).dmabuf).read() }
    } else {
        std::ptr::null()
    };
    let dmabuf = if dmabuf.is_null() {
        None
    } else {
        // SAFETY: the caller guarantees a non-null `dmabuf` readable for its
        // own `struct_size` bytes, and that field is the first of the struct.
        let dmabuf_size = unsafe { std::ptr::addr_of!((*dmabuf).struct_size).read() };
        if usize::try_from(dmabuf_size).map_or(true, |n| n < GF_DMABUF_V1_SIZE) {
            return None;
        }
        // SAFETY: `dmabuf_size` covers the first version, which ends after
        // `user_data`: every field read here lies inside the bytes the caller
        // guarantees readable.
        let (fd, release, user_data) = unsafe {
            (
                std::ptr::addr_of!((*dmabuf).fd).read(),
                std::ptr::addr_of!((*dmabuf).release).read(),
                std::ptr::addr_of!((*dmabuf).user_data).read(),
            )
        };
        if fd < 0 {
            return None;
        }
        Some(ParsedDmabuf {
            fd,
            release: release.map(|release| CRelease { release, user_data }),
        })
    };
    if pixels.is_null() && dmabuf.is_none() {
        return None;
    }
    let (damage, damage_count) =
        if usize::try_from(struct_size).is_ok_and(|n| n >= GF_FRAME_V2_SIZE) {
            // SAFETY: `struct_size` covers the second version, which ends after
            // `damage_count`, so both fields lie inside the bytes the caller
            // guarantees readable.
            unsafe {
                (
                    std::ptr::addr_of!((*frame).damage).read(),
                    std::ptr::addr_of!((*frame).damage_count).read(),
                )
            }
        } else {
            (std::ptr::null(), 0)
        };
    if damage_count > MAX_DAMAGE_RECTS {
        return None;
    }
    let input_echo = if usize::try_from(struct_size).is_ok_and(|n| n >= GF_FRAME_V4_SIZE) {
        // SAFETY: `struct_size` covers the fourth version, which ends after
        // `has_input_echo`, so both fields lie inside the bytes the caller
        // guarantees readable. The bool is read as a byte: a C `bool` is 0 or
        // 1, but a nonzero byte from a careless caller must not be a
        // `bool` with an invalid representation.
        unsafe {
            let has = std::ptr::addr_of!((*frame).has_input_echo)
                .cast::<u8>()
                .read();
            (has != 0).then(|| std::ptr::addr_of!((*frame).input_echo).read())
        }
    } else {
        None
    };
    Some(ParsedFrame {
        width,
        height,
        stride,
        pixels,
        timestamp_us,
        len: frame_byte_len(width, height, stride)?,
        damage: (!damage.is_null()).then_some((damage, damage_count as usize)),
        dmabuf,
        input_echo,
    })
}

/// Why a dmabuf frame was not prepared for the queue.
#[derive(Debug, PartialEq, Eq)]
enum DmabufRefusal {
    /// The descriptor could not be duplicated: an error of the call.
    Error,
    /// The library cannot read this buffer on its GPU; the embedder is to
    /// submit pixels.
    Unusable,
}

/// The library's own descriptor of the dmabuf of `f`, checked for what the
/// GPU import needs: a stride of whole pixels and a descriptor as large as
/// the frame. Attaches nothing of the embedder's: dropping the result only
/// closes the duplicate.
///
/// # Safety
/// `dmabuf.fd` must be an open descriptor for the duration of the call.
unsafe fn duplicate_dmabuf(
    f: &ParsedFrame,
    dmabuf: &ParsedDmabuf,
    refused: &AtomicBool,
) -> Result<OwnedFd, DmabufRefusal> {
    if refused.load(AtomicOrdering::Acquire) || !f.stride.is_multiple_of(4) {
        return Err(DmabufRefusal::Unusable);
    }
    // SAFETY: the caller guarantees `dmabuf.fd` open for this call, which
    // the borrow does not outlive.
    let fd = unsafe { BorrowedFd::borrow_raw(dmabuf.fd) }
        .try_clone_to_owned()
        .map_err(|_| DmabufRefusal::Error)?;
    // A dmabuf reports its size as the end of the file. The offset is put
    // back: it is shared with the caller's descriptor.
    let mut file = std::fs::File::from(fd);
    let size = file.seek(SeekFrom::End(0));
    let rewound = file.rewind();
    let need = u64::from(f.height - 1) * u64::from(f.stride) + u64::from(f.width) * 4;
    match (size, rewound) {
        (Ok(size), Ok(())) if size >= need => Ok(OwnedFd::from(file)),
        _ => Err(DmabufRefusal::Unusable),
    }
}

/// The submission a validated frame describes, copying its pixels and
/// turning its rectangles into tiles.
///
/// For a dmabuf frame, `dmabuf` is the library's descriptor of it and the
/// flag the frame thread sets when the GPU refuses it; neither `f.pixels`
/// nor `f.damage` is read. The submission owns the embedder's `release` from
/// here on, and calls it when dropped.
///
/// # Safety
/// Without `dmabuf`, `f.pixels` must be valid for `f.len` bytes, and the
/// rectangles of `f.damage` for their count.
unsafe fn submission_of(
    f: &ParsedFrame,
    dmabuf: Option<(OwnedFd, &Arc<AtomicBool>)>,
) -> FrameSubmission {
    if let Some((fd, refused)) = dmabuf {
        let release = f.dmabuf.as_ref().and_then(|d| d.release.as_ref());
        let release = release.map(|r| CRelease {
            release: r.release,
            user_data: r.user_data,
        });
        let frame = DmabufFrame::new(fd).report_cpu_ingest(refused.clone());
        // Nothing below can unwind: once `release` is attached, the frame is
        // queued and the call returns 0.
        return FrameSubmission {
            width: f.width,
            height: f.height,
            stride: f.stride,
            pixels: Vec::new().into(),
            dmabuf_fd: Some(match release {
                Some(release) => frame.on_release(move || release.call()),
                None => frame,
            }),
            timestamp_us: f.timestamp_us,
            content: Content::Pixels,
            damage: FrameDamage::Unknown,
            capture_start_ns: 0,
            capture_done_ns: 0,
            input_echo: f.input_echo,
        };
    }
    let damage = f.damage.map_or(FrameDamage::Unknown, |(rects, count)| {
        let mut hint = TileBits::new(f.width, f.height);
        // A zero count never forms the slice: `rects` may then be any
        // non-null pointer.
        let rects = if count == 0 {
            &[]
        } else {
            // SAFETY: the caller guarantees `rects` valid for `count`
            // rectangles.
            unsafe { std::slice::from_raw_parts(rects, count) }
        };
        for r in rects {
            hint.set_rect(r.x, r.y, r.width, r.height);
        }
        FrameDamage::Tiles {
            hint,
            verify: TileBits::new(f.width, f.height),
        }
    });
    FrameSubmission {
        width: f.width,
        height: f.height,
        stride: f.stride,
        // SAFETY: the caller guarantees `pixels` valid for `len` bytes.
        pixels: unsafe { std::slice::from_raw_parts(f.pixels, f.len) }
            .to_vec()
            .into(),
        dmabuf_fd: None,
        timestamp_us: f.timestamp_us,
        content: Content::Pixels,
        damage,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: f.input_echo,
    }
}

/// Submit a frame without waiting. Never blocks, and may be called from any
/// thread, concurrently with `gf_server_submit_frame`; frames from
/// concurrent callers reach the encoder in the order they took a queue slot.
///
/// Returns:
/// - `0`  -- queued.
/// - `1`  -- the queue is full: nothing was copied and the frame is dropped.
///   The library keeps nothing and retries nothing, so the client goes on
///   showing an older frame until a later call returns `0`. Submit the
///   *latest* pixels again then, not the dropped ones.
/// - `3`  -- the frame is a dmabuf (`frame->dmabuf`) and the library cannot
///   read it on its GPU: the stride is not a multiple of 4, the descriptor
///   is smaller than the frame or has no size, or the GPU refused to import
///   an earlier dmabuf of this server. Nothing was queued and `release` is
///   not called. Submit this frame as pixels, and stop submitting dmabufs
///   to this server: the answer will not change. (A server always has a
///   GPU: `gf_server_new` fails without one. After a refused import the
///   library still shows the dmabuf frames it had taken, reading them
///   through a CPU mapping.)
/// - `-1` -- error: a null argument, `frame->struct_size` below the first
///   version's size, a bad geometry (as for `gf_server_submit_frame`), a
///   `damage_count` above 65536 (with or without `damage`), null `pixels`
///   without a dmabuf, a `GfDmabuf` with a `struct_size` below its own or a
///   descriptor that is negative or cannot be duplicated, or the server has
///   shut down. `release` is not called.
///
/// Quality refinement of a still picture advances with the submissions, so
/// an embedder whose screen goes still keeps ticking with
/// `gf_server_try_submit_unchanged`, after a dmabuf frame as after a pixels
/// frame. The dmabuf is not held for them: `release` runs when the frame was
/// processed, and the embedder may draw into the buffer again while it
/// ticks. Nor is a copy of the picture, as a rule: processing a dmabuf frame
/// copies it into an image on the library's GPU, and that image, the memory
/// of one frame there, is freed once the frame is sent unless some part of
/// the picture went out lossy or is still being refined, in which case it is
/// kept until that part has been sent again exactly. Ticks are taken either
/// way.
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`, and must not be destroyed
/// (`gf_server_destroy`) until this call has returned. `frame` must be
/// aligned for `GfFrame` and point to memory readable for
/// `frame->struct_size` bytes, whose `pixels` is valid for `stride * height`
/// bytes and whose `damage`, when not null, for `damage_count` rectangles;
/// none of them may be written by another thread during the call. With a
/// `dmabuf`, that pointer must be aligned for `GfDmabuf` and readable for
/// its own `struct_size` bytes, its `fd` must stay open during the call, and
/// its `release` and `user_data` must be callable from any thread until
/// `release` was called; `pixels` and `damage` are then not read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_try_submit_frame(
    handle: GfServerHandle,
    frame: *const GfFrame,
) -> i32 {
    if handle.is_null() || frame.is_null() {
        return -1;
    }
    // Before the slot, so a bad frame is -1 even when the queue is full.
    // SAFETY: `frame` is non-null and the caller guarantees it readable for
    // its own `struct_size` bytes.
    let Some(f) = guarded(None, || unsafe { parse_frame(frame) }) else {
        return -1;
    };
    // SAFETY: the caller guarantees `handle` came from `gf_server_new*` and
    // has not been destroyed.
    let ffi = unsafe { &*handle };
    // SAFETY: `f` came from `parse_frame`, whose pointers the caller
    // guarantees valid during this call: `pixels` for `stride * height`
    // bytes, `damage` for `damage_count` rectangles, and the descriptor of
    // `dmabuf` open.
    let queued = guarded(-1, || unsafe {
        try_queue(&f, &ffi.dmabuf_refused, &ffi.server)
    });
    if queued == 0 {
        // Guarded apart: the frame is queued and its `release` will run, so
        // nothing after it may turn the `0` into an error.
        guarded((), || {
            ffi.pixels_wanted.pixels_queued(ffi.server.feedback());
        });
    }
    queued
}

/// Where `gf_server_try_submit_frame` queues: the server, or a queue of the
/// tests.
trait FrameQueue {
    /// [`GhostframeServer::try_submit_frame`].
    fn try_submit(
        &self,
        make_frame: impl FnOnce() -> FrameSubmission,
    ) -> Result<(), TrySubmitError>;
}

impl FrameQueue for GhostframeServer {
    fn try_submit(
        &self,
        make_frame: impl FnOnce() -> FrameSubmission,
    ) -> Result<(), TrySubmitError> {
        self.try_submit_frame(make_frame)
    }
}

/// Queue a validated frame; the return value is
/// `gf_server_try_submit_frame`'s. The embedder's `release` is attached only
/// to a frame that has its slot in the queue, so it runs for a `0` and for
/// nothing else.
///
/// # Safety
/// `f.pixels` must be valid for `f.len` bytes and the rectangles of
/// `f.damage` for their count, or the descriptor of `f.dmabuf` open.
unsafe fn try_queue(f: &ParsedFrame, refused: &Arc<AtomicBool>, queue: &impl FrameQueue) -> i32 {
    let dmabuf = match &f.dmabuf {
        None => None,
        // SAFETY: the caller guarantees the descriptor open.
        Some(dmabuf) => match unsafe { duplicate_dmabuf(f, dmabuf, refused) } {
            Ok(fd) => Some((fd, refused)),
            Err(DmabufRefusal::Unusable) => return 3,
            Err(DmabufRefusal::Error) => return -1,
        },
    };
    // SAFETY: the caller's guarantees are those of `submission_of`.
    match queue.try_submit(|| unsafe { submission_of(f, dmabuf) }) {
        Ok(()) => 0,
        Err(TrySubmitError::Full) => 1,
        Err(TrySubmitError::Closed) => -1,
    }
}

/// The tick of a screen that did not change.
fn unchanged_tick(width: u32, height: u32, timestamp_us: u32) -> FrameSubmission {
    FrameSubmission {
        width,
        height,
        stride: width * 4,
        pixels: Vec::new().into(),
        dmabuf_fd: None,
        timestamp_us,
        content: Content::Unchanged,
        damage: FrameDamage::Unknown,
        capture_start_ns: 0,
        capture_done_ns: 0,
        input_echo: None,
    }
}

/// Tell the library that the screen is still what the last frame it took
/// showed (the last `gf_server_try_submit_frame` that returned `0`), of
/// `width` x `height` pixels. Never blocks; callable from any thread.
///
/// The library sharpens a picture that stopped changing a little more with
/// every submission, so an embedder that renders nothing while its screen is
/// still calls this instead, at about its frame rate, for as long as a client
/// is connected. It costs no pixel copy.
///
/// Returns:
/// - `0`  -- queued.
/// - `1`  -- the queue is full: the tick is dropped, and the next one says
///   the same.
/// - `2`  -- the library holds no screen to apply a tick to: before the
///   first frame, while a client that just connected is still being sent
///   whole pictures, after a frame the library dropped, or when a part of
///   the picture has to be sent again and the library has freed its copy of
///   the last dmabuf frame. Nothing was queued.
///   Submit the current pixels (either submit function) and tick again once
///   they are queued. This repeats for a few tens of frames after a client
///   connects, and a tick can be answered `2` once more after the pixels
///   went in. It also repeats for as long as the library drops every frame
///   (a GPU that fails, say): an embedder that renders only to answer a
///   `2` should give up after some tens in a row.
/// - `-1` -- error: a null handle, a size the library does not serve, or the
///   server has shut down.
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_try_submit_unchanged(
    handle: GfServerHandle,
    width: u32,
    height: u32,
    timestamp_us: u32,
) -> i32 {
    if handle.is_null()
        || width == 0
        || height == 0
        || width > MAX_FRAME_DIM
        || height > MAX_FRAME_DIM
    {
        return -1;
    }
    // SAFETY: the caller guarantees `handle` came from `gf_server_new*` and
    // has not been destroyed.
    let ffi = unsafe { &*handle };
    guarded(-1, || {
        if ffi.pixels_wanted.before_tick(ffi.server.feedback()) {
            return 2;
        }
        let queued = ffi
            .server
            .try_submit_frame(|| unchanged_tick(width, height, timestamp_us));
        match queued {
            Ok(()) => 0,
            Err(TrySubmitError::Full) => 1,
            Err(TrySubmitError::Closed) => -1,
        }
    })
}

/// The function an embedder gives `gf_log_set_callback` to receive the
/// library's log records, or null (which that function refuses). See it for
/// the contract.
///
/// `level` is `1` error, `2` warn, `3` info, `4` debug, `5` trace. `target`
/// is the Rust module path the record came from, `message` the record's text
/// followed by its fields as ` key=value`; both are NUL-terminated UTF-8,
/// valid only during the call.
pub type GfLogCallback = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        level: u32,
        target: *const c_char,
        message: *const c_char,
    ),
>;

/// A non-null `GfLogCallback`.
type LogCallbackFn = unsafe extern "C" fn(*mut c_void, u32, *const c_char, *const c_char);

/// The `level` argument of a `GfLogCallback` for a `tracing` level.
fn log_level_number(level: &Level) -> u32 {
    match *level {
        Level::ERROR => 1,
        Level::WARN => 2,
        Level::INFO => 3,
        Level::DEBUG => 4,
        Level::TRACE => 5,
    }
}

/// Whether `max_level` is one of the `gf_log_set_callback` levels, `1..=5`.
fn is_log_level(max_level: u32) -> bool {
    (1..=5).contains(&max_level)
}

/// The filter that passes the records up to `max_level`: `0` (no callback)
/// passes none.
fn log_level_filter(max_level: u32) -> LevelFilter {
    match max_level {
        1 => LevelFilter::ERROR,
        2 => LevelFilter::WARN,
        3 => LevelFilter::INFO,
        4 => LevelFilter::DEBUG,
        5 => LevelFilter::TRACE,
        _ => LevelFilter::OFF,
    }
}

/// `text` as a C string. An interior NUL would end the string early, so each
/// one becomes U+FFFD.
fn log_c_string(text: &str) -> CString {
    let cleaned = if text.contains('\0') {
        Cow::Owned(text.replace('\0', "\u{FFFD}"))
    } else {
        Cow::Borrowed(text)
    };
    CString::new(cleaned.as_bytes()).unwrap_or_default()
}

/// Collects an event's message and fields in a form similar to the `fmt`
/// layer's: the message, then ` key=value` for each other field. Values go
/// through `Debug` (so a string value is quoted) except the message itself,
/// which is printed as is, and an error, which is printed with its chain of
/// sources.
#[derive(Default)]
struct LogLineVisitor {
    message: String,
    fields: String,
}

impl LogLineVisitor {
    /// The message followed by the fields; the fields alone, without their
    /// leading space, for an event that has no message.
    fn into_line(self) -> String {
        if self.message.is_empty() {
            return self.fields.trim_start().to_owned();
        }
        let mut line = self.message;
        line.push_str(&self.fields);
        line
    }
}

impl Visit for LogLineVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        // Writing to a String cannot fail.
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.fields, " {}={value:?}", field.name());
        }
    }

    fn record_error(&mut self, field: &Field, value: &(dyn std::error::Error + 'static)) {
        let _ = write!(self.fields, " {}={value}", field.name());
        let mut source = value.source();
        while let Some(cause) = source {
            let _ = write!(self.fields, ": {cause}");
            source = cause.source();
        }
    }
}

thread_local! {
    /// Set while this thread is inside the embedder's log callback, so that
    /// a record logged from within it is dropped instead of recursing, and
    /// so that the functions that wait for callbacks refuse to run there.
    static IN_LOG_CALLBACK: Cell<bool> = const { Cell::new(false) };
}

/// What `gf_log_set_callback` was given.
struct LogDestination {
    callback: LogCallbackFn,
    user_data: *mut c_void,
}

// SAFETY: `user_data` is only ever passed back to `callback`, never
// dereferenced here. `gf_log_set_callback` makes the embedder responsible for
// its being usable from any thread, concurrently, until `gf_log_clear_callback`
// returns.
unsafe impl Send for LogDestination {}
// SAFETY: as for `Send`: the destination has no interior state of its own.
unsafe impl Sync for LogDestination {}

/// Where the `tracing` layer sends records, and the level it lets through.
///
/// Delivering holds `destination` for reading around the callback, so records
/// on several threads run it concurrently, and removing it takes the write
/// lock, which waits for the callbacks in flight. The level is stored as `0`
/// before the write lock is asked for, so new records fail `enabled` and never
/// reach the lock: a clear waits only for the records already past it, and a
/// busy logger cannot starve it (`std`'s lock does not promise to prefer
/// writers). A thread already inside the callback never takes the lock again
/// (`IN_LOG_CALLBACK` is checked before `read()`), so a reader cannot deadlock
/// against the writer.
///
/// No tracing event may be emitted while the write lock is held: delivering
/// it would wait for that lock.
struct LogSlot {
    destination: RwLock<Option<LogDestination>>,
    /// The `max_level` of the installed destination, `0` while there is none:
    /// the layer's `enabled` reads it, so nothing is formatted then.
    max_level: AtomicU32,
}

impl LogSlot {
    const fn new() -> Self {
        Self {
            destination: RwLock::new(None),
            max_level: AtomicU32::new(0),
        }
    }

    /// Change the level and have `tracing` recompute the callsite interest
    /// and its global maximum level, which our `max_level_hint` feeds. Called
    /// with the write lock held, so that two rebuilds cannot finish out of
    /// order. The rebuild only calls the layer's `register_callsite` and
    /// `max_level_hint`, which take no lock of ours.
    fn set_level(&self, max_level: u32) {
        self.max_level.store(max_level, AtomicOrdering::Release);
        tracing::callsite::rebuild_interest_cache();
    }

    /// Install `destination` unless one is there. `subscribe` makes sure the
    /// subscriber that reads this slot is in place; it runs under the write
    /// lock, only when the slot is free, and when it returns `false` nothing
    /// is installed. Returns whether it installed.
    fn install(
        &self,
        destination: LogDestination,
        max_level: u32,
        subscribe: impl FnOnce() -> bool,
    ) -> bool {
        if log_callback_running_here() {
            return false;
        }
        let mut installed = self
            .destination
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if installed.is_some() || !subscribe() {
            return false;
        }
        *installed = Some(destination);
        self.set_level(max_level);
        true
    }

    /// Remove the destination and wait for the callbacks running on other
    /// threads. `0` when it is gone (also when there was none), `-1` when
    /// called from inside the callback, which cannot wait for itself.
    fn clear(&self) -> i32 {
        if log_callback_running_here() {
            return -1;
        }
        // New records are refused before the lock, so that they do not queue
        // behind it while it waits.
        self.max_level.store(0, AtomicOrdering::Release);
        let mut installed = self
            .destination
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // A set that won the lock in between stored its level.
        *installed = None;
        self.set_level(0);
        0
    }
}

/// Whether the calling thread is inside the embedder's log callback.
fn log_callback_running_here() -> bool {
    IN_LOG_CALLBACK.try_with(Cell::get).unwrap_or(false)
}

/// The slot behind the process-global subscriber.
static GLOBAL_LOG_SLOT: LogSlot = LogSlot::new();

/// Whether the global subscriber of this library's `tracing` is ours. It can
/// be set once per process, so it stays after `gf_log_clear_callback`.
static GLOBAL_LOG_SUBSCRIBER: AtomicBool = AtomicBool::new(false);

/// The `tracing` layer behind `gf_log_set_callback`.
struct LogCallbackLayer {
    slot: &'static LogSlot,
}

impl LogCallbackLayer {
    fn deliver(&self, destination: &LogDestination, event: &Event<'_>) {
        let mut visitor = LogLineVisitor::default();
        event.record(&mut visitor);
        let line = visitor.into_line();
        let metadata = event.metadata();
        let target = log_c_string(metadata.target());
        let message = log_c_string(&line);
        // SAFETY: `callback` and `user_data` are what the embedder gave
        // `gf_log_set_callback`, which requires them valid until
        // `gf_log_clear_callback` returns, and that waits for this call (the
        // caller holds the slot's read lock); both strings are NUL-terminated
        // and outlive the call.
        unsafe {
            (destination.callback)(
                destination.user_data,
                log_level_number(metadata.level()),
                target.as_ptr(),
                message.as_ptr(),
            );
        }
    }
}

impl<S: Subscriber> Layer<S> for LogCallbackLayer {
    // The level changes at run time, so the callsites must not cache it:
    // `enabled` is asked for each record.
    fn register_callsite(&self, _metadata: &'static Metadata<'static>) -> Interest {
        Interest::sometimes()
    }

    fn enabled(&self, metadata: &Metadata<'_>, _ctx: Context<'_, S>) -> bool {
        metadata.is_event()
            && log_level_number(metadata.level())
                <= self.slot.max_level.load(AtomicOrdering::Acquire)
    }

    // Lets `tracing` skip the records above the level before they reach
    // `enabled`; recomputed by `LogSlot::set_level`.
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(log_level_filter(
            self.slot.max_level.load(AtomicOrdering::Acquire),
        ))
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        // Before the lock: a record logged from inside the callback must not
        // wait for a writer that waits for this very callback.
        let Ok(false) = IN_LOG_CALLBACK.try_with(|inside| inside.replace(true)) else {
            return;
        };
        {
            let installed = self
                .slot
                .destination
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(destination) = installed.as_ref() {
                guarded((), || self.deliver(destination, event));
            }
        }
        let _ = IN_LOG_CALLBACK.try_with(|inside| inside.set(false));
    }
}

/// The subscriber that sends the records of `slot` to its destination.
fn log_callback_subscriber(slot: &'static LogSlot) -> impl Subscriber + Send + Sync {
    Registry::default().with(LogCallbackLayer { slot })
}

/// Makes the global subscriber ours, once. `false` when another subscriber
/// of this library's `tracing` already is the global default.
fn ensure_global_log_subscriber() -> bool {
    if GLOBAL_LOG_SUBSCRIBER.load(AtomicOrdering::Acquire) {
        return true;
    }
    let set =
        tracing::subscriber::set_global_default(log_callback_subscriber(&GLOBAL_LOG_SLOT)).is_ok();
    GLOBAL_LOG_SUBSCRIBER.store(set, AtomicOrdering::Release);
    set
}

/// Route the library's log records (the `tracing` events of this library and
/// of its dependencies) to `callback`, so that an embedder sees what the
/// library says, for instance why a frame was refused, in its own log.
/// Without it the library's logs go nowhere: it installs no subscriber of
/// its own.
///
/// Call it before `gf_server_new` or `gf_server_new_with_options`, so that
/// nothing from the start of a server is lost; it needs no server and can be
/// called when the process starts. `max_level` is the most verbose level
/// wanted: `1` error, `2` warn, `3` info, `4` debug, `5` trace. Records above
/// it cost next to nothing (they are not even formatted), so the library's
/// per-frame lines are free at `3` or below.
///
/// The callback receives `user_data`, the record's level (`1` to `5`, as for
/// `max_level`), its target (the Rust module path it comes from) and its
/// message: the text, then each field as ` key=value`, in a form similar to
/// the Rust `fmt` logger's (a string field is quoted, an error is followed by
/// its chain of sources). Both strings are UTF-8 and NUL-terminated and valid
/// only during the call: copy what you keep. A NUL inside a message or
/// target is replaced by U+FFFD, so the string is never cut short.
///
/// The callback is called on whichever thread logs, including the library's
/// own runtime threads, and possibly on several at once: it must be thread
/// safe and return promptly. It must not call back into this library, and
/// must not unwind (no C++ exception, no `longjmp`). The one exception to
/// "not call back into this library": `gf_log_set_callback` and
/// `gf_log_clear_callback` may be called from the callback, and return `-1`
/// there. The library can log while it holds its own locks, so the callback
/// must not wait for any thread that may log through the library (its own
/// threads included): queue the record and return. Because
/// `gf_log_clear_callback` waits for running callbacks, and while it waits
/// it can hold back other logging threads, the callback may take a lock only
/// if no thread holds that lock while calling into this library, and
/// `gf_log_clear_callback` must not be called by a thread holding a lock the
/// callback may take. A record logged by the library from inside the
/// callback itself is dropped.
///
/// Only `tracing` events are forwarded: records that dependencies emit
/// through the `log` crate are not.
///
/// One callback is installed at a time. `user_data` must stay valid, and
/// `callback` callable, until `gf_log_clear_callback` has returned `0`; an
/// embedder that can be unloaded (a plugin) must call it before it goes.
/// Calling it before or after `gf_server_destroy` is safe; after keeps the
/// records of the shutdown.
/// After that, this function can be called again, with a different callback,
/// `user_data` and `max_level`, which applies from that call on.
///
/// Returns:
/// - `0`  -- installed.
/// - `-1` -- error: a null `callback`, a `max_level` outside `1..=5`, a
///   callback already installed (clear it first), a call from inside the
///   callback, or another `tracing` subscriber is already the global default
///   of this library's copy of `tracing`. Nothing was changed. The library
///   links its own copy of `tracing`, so a subscriber of the host process is a
///   separate one and does not make this fail; and each ghostframe library
///   loaded in a process needs its own call.
#[unsafe(no_mangle)]
pub extern "C" fn gf_log_set_callback(
    callback: GfLogCallback,
    user_data: *mut c_void,
    max_level: u32,
) -> i32 {
    let (Some(callback), true) = (callback, is_log_level(max_level)) else {
        return -1;
    };
    guarded(-1, || {
        let destination = LogDestination {
            callback,
            user_data,
        };
        if GLOBAL_LOG_SLOT.install(destination, max_level, ensure_global_log_subscriber) {
            0
        } else {
            -1
        }
    })
}

/// Remove the callback of `gf_log_set_callback`, and wait for the calls of it
/// that are running on other threads. When this returns `0` the callback is
/// not running on any thread and is never called again, until a new one is
/// set: the embedder may free `user_data` and unload the code of the callback.
///
/// Because it waits, the callback must not be blocked on a thread that calls
/// this function, and the caller must hold no lock the callback may take (see
/// `gf_log_set_callback`). Records logged meanwhile on other threads may wait
/// for it too, or are dropped.
///
/// Returns:
/// - `0`  -- no callback is installed any more; also when there was none.
/// - `-1` -- called from inside the callback, which cannot wait for itself.
///   Nothing was changed.
#[unsafe(no_mangle)]
pub extern "C" fn gf_log_clear_callback() -> i32 {
    guarded(-1, || GLOBAL_LOG_SLOT.clear())
}

/// Run an FFI body, returning `on_panic` if it unwinds. A panic crossing
/// the C boundary aborts the whole process on Rust 1.81 and later.
fn guarded<T>(on_panic: T, f: impl FnOnce() -> T) -> T {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(v) => v,
        Err(payload) => {
            // Leak the payload: its Drop could itself panic, outside the
            // catch. Write via `writeln!` and ignore errors: `eprintln!`
            // panics on a closed stderr.
            #[expect(
                clippy::mem_forget,
                reason = "leaking the payload is the point: its Drop could itself panic, outside the catch"
            )]
            std::mem::forget(payload);
            let _ = writeln!(
                std::io::stderr(),
                "ghostframe ffi: panic caught at the C boundary"
            );
            on_panic
        }
    }
}

/// Largest frame edge accepted over the C boundary. Downstream tiling sizes
/// its state from `cols * rows` in u32, so unbounded dimensions from a caller
/// would wrap or demand gigabytes before any pixel is read.
const MAX_FRAME_DIM: u32 = ghostframe_lib::MAX_SERVED_DIMENSION;

/// Validate a caller-supplied frame geometry and return the byte length of
/// the pixel buffer (`stride * height`), or `None` if it is unusable.
///
/// Rejects zero or oversized dimensions, a stride too small for a BGRA row,
/// and a total that does not fit in `u32` (the tiling code indexes with u32
/// arithmetic). The product is formed in `usize` with checked arithmetic.
fn frame_byte_len(width: u32, height: u32, stride: u32) -> Option<usize> {
    if width == 0 || height == 0 || width > MAX_FRAME_DIM || height > MAX_FRAME_DIM {
        return None;
    }
    if stride < width.checked_mul(4)? {
        return None;
    }
    let len = (stride as usize).checked_mul(height as usize)?;
    if len > u32::MAX as usize {
        return None;
    }
    Some(len)
}

/// Validate the geometry and copy the caller's pixels.
///
/// # Safety
/// `pixels` must be valid for `stride * height` bytes.
unsafe fn copy_frame(pixels: *const u8, width: u32, height: u32, stride: u32) -> Option<Vec<u8>> {
    let len = frame_byte_len(width, height, stride)?;
    // SAFETY: `frame_byte_len` returned `len == stride * height`, non-zero
    // because width, height and stride are all non-zero, and that is exactly
    // the byte count the caller promised `pixels` is valid for reads of. A
    // pointer valid for a non-zero read is non-null and lies within one
    // allocation, which bounds `len` by `isize::MAX`. `u8` has alignment 1.
    // The slice is copied out before returning, so it never outlives the
    // caller's buffer; "valid" also means no other thread writes the buffer
    // until this call returns (the `# Safety` doc does not spell that out).
    Some(unsafe { std::slice::from_raw_parts(pixels, len) }.to_vec())
}

/// Number of WebTransport clients currently connected.
///
/// `0` means no consumer exists for a frame, so the caller's capture loop
/// should skip the scrape entirely: without this gate a capture backend keeps
/// copying full framebuffers at the frame rate regardless of demand. Returns
/// `0` for a null handle, which is also the "do not capture" answer — a
/// caller that lost its handle has nothing to feed anyway.
///
/// Non-blocking. Prefer `gf_server_wait_for_client` while idle rather than
/// polling this in a sleep loop: the sleep interval lands in full between a
/// client connecting and the first frame being captured.
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`, or null, and must not be destroyed
/// (`gf_server_destroy`) until this call has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_connected_session_count(handle: GfServerHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: `handle` was checked non-null above, and the caller promised it
    // is a valid pointer from `gf_server_new` or `gf_server_new_with_options`
    // (the `# Safety` doc names only the first; both make the same
    // `Box<FfiHandle>`). That has to hold until this call
    // returns, so the caller must not pass it to `gf_server_destroy` meanwhile
    // (the `# Safety` doc says only "valid" and does not spell this out). The
    // shared borrow ends with this call.
    guarded(0, || unsafe { (*handle).server.connected_session_count() })
}

/// Block until at least one WebTransport client is connected.
///
/// This is the idle gate for a C capture loop: it wakes on the connect event
/// itself, so the first frame goes out without the latency a poll interval
/// would add. Returns as soon as a client is already connected.
///
/// `timeout_ms` of 0 waits indefinitely.
///
/// Returns:
/// - `> 0` — the number of connected clients; start capturing.
/// - `0`   — `timeout_ms` elapsed with no client. Call again to keep waiting.
/// - `-1`  — terminal: null handle, or the server event loop has exited and no
///   client can ever arrive. The caller should stop, not retry.
///
/// Blocks the calling thread. The server's own event loop runs on its internal
/// multi-threaded runtime and keeps making progress meanwhile, which is what
/// lets the client this call is waiting for actually connect.
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`, or null, and must not be destroyed
/// (`gf_server_destroy`) until this call has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_wait_for_client(handle: GfServerHandle, timeout_ms: u32) -> i32 {
    if handle.is_null() {
        return -1;
    }
    guarded(-1, || {
        // SAFETY: `handle` was checked non-null above, and the caller promised
        // it is a valid pointer from `gf_server_new` or
        // `gf_server_new_with_options` (the `# Safety` doc names only the
        // first; both make the same `Box<FfiHandle>`). That has to hold until
        // this call returns, which includes the whole `block_on` below, so the
        // caller must not pass it to `gf_server_destroy` meanwhile (the
        // `# Safety` doc says only "valid" and does not spell this out). Only a
        // shared reference is taken, and it does not outlive this closure.
        let ffi = unsafe { &*handle };
        let wait = ffi.server.wait_for_client();

        let connected = if timeout_ms == 0 {
            match ffi._rt.block_on(wait) {
                Ok(n) => n,
                Err(_) => return -1,
            }
        } else {
            let dur = std::time::Duration::from_millis(u64::from(timeout_ms));
            match ffi._rt.block_on(tokio::time::timeout(dur, wait)) {
                // Timed out: no client yet, but the server is still alive.
                Err(_) => return 0,
                Ok(Ok(n)) => n,
                Ok(Err(_)) => return -1,
            }
        };

        // `wait_for_client` only returns Ok on a non-zero count, so this cannot
        // collide with the timeout return. Saturate rather than wrap: a count
        // past i32::MAX is impossible here (it is bounded by live QUIC
        // connections), and clamping keeps the sign contract regardless.
        i32::try_from(connected).unwrap_or(i32::MAX)
    })
}

/// Destroy a GhostframeServer and free its resources.
///
/// Stops the server's threads and waits for any callback in flight to
/// return, so after this returns no callback is running and none will run.
/// Then calls the input `release_held` callback, if one was given, on the
/// calling thread. Must not be called from a callback.
///
/// Every dmabuf frame the library still holds is given back: when this
/// returns, `release` (see `GfDmabuf`) has been called for every
/// `gf_server_try_submit_frame` that returned `0`, with no exception, and
/// will not be called again. A frame that is being processed is waited for,
/// however long its GPU or encoder call takes: this function does not return
/// while a `release` is owed. Processing a frame normally takes a few
/// milliseconds; a GPU or encoder driver call that never returns makes this
/// function never return either (the library logs a warning after 1.5 s).
///
/// # Safety
/// `handle` must be a valid pointer from `gf_server_new` or
/// `gf_server_new_with_options`, or null. No other call on `handle` may be in
/// flight, and none may start, once this call begins: the handle is freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_server_destroy(handle: GfServerHandle) {
    if !handle.is_null() {
        guarded((), || {
            // SAFETY: `handle` was checked non-null above, and the caller
            // promised it is a valid pointer from `gf_server_new` or
            // `gf_server_new_with_options`, which made it with `Box::into_raw`
            // of a `Box<FfiHandle>`. The contract is that it is destroyed once
            // and no other `gf_server_*` call on it is still running (the
            // `# Safety` doc says only "valid" and does not spell this out), so
            // this is its only owner and the allocation is freed once.
            let FfiHandle {
                server, _rt, input, ..
            } = *unsafe { Box::from_raw(handle) };
            tear_down(server, _rt, input);
        });
    }
}

/// The server first, then the runtime: dropping the runtime cancels the
/// event-loop task and joins every worker thread, a callback running on one
/// included. Only then is it safe to ask the embedder to release what it
/// holds: nothing can press another key behind that call. Generic so the
/// order can be tested without a live server.
fn tear_down<S, R>(server: S, runtime: R, input: Option<Arc<dyn InputInjector>>) {
    drop(server);
    drop(runtime);
    if let Some(input) = input {
        input.release_held();
    }
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Redacted URLs plus an interactive join would wait forever for a
    /// sign-in nobody can see.
    #[test]
    fn embedder_config_redacts_urls_and_never_waits_for_a_person() {
        let c = embedder_config("h".into(), "/s".into(), String::new());
        assert!(c.redact_auth_urls && c.non_interactive);
        assert_eq!(c.authkey, "", "no key ever reaches tsnet");
    }

    /// stride * height = 2^32 wraps to 0 in u32; it must be rejected, not accepted as
    /// an empty or short buffer.
    #[test]
    fn frame_byte_len_rejects_what_u32_would_wrap() {
        // 16384 rows of 262144 bytes = 2^32: wraps to 0 in u32.
        assert_eq!(frame_byte_len(16384, 16384, 262144), None);
        assert_eq!(frame_byte_len(u32::MAX, u32::MAX, u32::MAX), None);
    }

    #[test]
    fn frame_byte_len_accepts_normal_and_rejects_degenerate() {
        assert_eq!(frame_byte_len(1920, 1080, 1920 * 4), Some(1920 * 4 * 1080));
        assert_eq!(frame_byte_len(1920, 1080, 8192), Some(8192 * 1080));
        assert_eq!(frame_byte_len(0, 10, 40), None);
        assert_eq!(frame_byte_len(10, 0, 40), None);
        // Stride too small for the row: would read short rows.
        assert_eq!(frame_byte_len(10, 10, 39), None);
        assert_eq!(frame_byte_len(MAX_FRAME_DIM + 1, 10, u32::MAX), None);
        // The grid's limit: 254 tiles of 32 px.
        assert_eq!(MAX_FRAME_DIM, 8128);
        assert!(frame_byte_len(MAX_FRAME_DIM, 10, MAX_FRAME_DIM * 4).is_some());
    }

    /// `copy_frame` is what `gf_server_submit_frame` calls: a bad geometry
    /// must yield None without touching the pointer, a good one the bytes.
    #[test]
    fn copy_frame_validates_before_reading() {
        let dangling = std::ptr::NonNull::<u8>::dangling().as_ptr();
        // SAFETY: the two rejected calls fail geometry validation before
        // `copy_frame` touches `pixels`, so the dangling pointer is never
        // read. The accepted call passes `px.as_ptr()`: `px` holds 32 bytes,
        // exactly `stride * height` (16 * 2), and outlives the call.
        unsafe {
            assert!(copy_frame(dangling, 65536, 65536, 65536).is_none());
            assert!(copy_frame(dangling, 4, 4, 15).is_none());
            let px: Vec<u8> = (0..32).collect();
            assert_eq!(copy_frame(px.as_ptr(), 4, 2, 16).as_deref(), Some(&px[..]));
        }
    }

    #[test]
    fn submit_frame_rejects_null_handle_and_null_pixels() {
        let px = [0u8; 4];
        // SAFETY: both calls return at the null checks, before either pointer
        // is dereferenced: the first has a null handle, the second null
        // pixels, so the bogus dangling handle is never read through. `px`
        // is a live 4-byte array anyway.
        unsafe {
            assert_eq!(
                gf_server_submit_frame(std::ptr::null_mut(), 1, 1, 4, px.as_ptr(), 0),
                -1
            );
            // Non-null but bogus handle is never dereferenced because pixels
            // is checked in the same condition.
            let bogus = std::ptr::NonNull::<FfiHandle>::dangling().as_ptr();
            assert_eq!(
                gf_server_submit_frame(bogus, 1, 1, 4, std::ptr::null(), 0),
                -1
            );
        }
    }

    #[test]
    fn try_submit_frame_rejects_null_arguments_before_the_handle_is_used() {
        let bogus = std::ptr::NonNull::<FfiHandle>::dangling().as_ptr();
        let px = [0u8; 4];
        let frame = GfFrame {
            struct_size: GF_FRAME_V1_SIZE as u32,
            width: 1,
            height: 1,
            stride: 4,
            pixels: px.as_ptr(),
            timestamp_us: 0,
            damage: std::ptr::null(),
            damage_count: 0,
            dmabuf: std::ptr::null(),
            input_echo: 0,
            has_input_echo: false,
        };
        // SAFETY: each call has a null argument and returns at the null check,
        // before the dangling handle or the frame is read.
        unsafe {
            assert_eq!(gf_server_try_submit_frame(std::ptr::null_mut(), &frame), -1);
            assert_eq!(gf_server_try_submit_frame(bogus, std::ptr::null()), -1);
        }
    }

    fn frame_of(px: &[u8; 16], width: u32, height: u32, stride: u32) -> GfFrame {
        GfFrame {
            struct_size: GF_FRAME_V1_SIZE as u32,
            width,
            height,
            stride,
            pixels: px.as_ptr(),
            timestamp_us: 9,
            damage: std::ptr::null(),
            damage_count: 0,
            dmabuf: std::ptr::null(),
            input_echo: 0,
            has_input_echo: false,
        }
    }

    fn verdicts(kinds: &[FeedbackKind]) -> Vec<ghostframe_lib::FrameFeedback> {
        kinds
            .iter()
            .map(|kind| ghostframe_lib::FrameFeedback {
                timestamp_us: 0,
                width: 64,
                height: 64,
                kind: kind.clone(),
            })
            .collect()
    }

    #[test]
    fn a_tick_wants_pixels_until_a_frame_was_queued() {
        let wanted = PixelsWanted::new();
        let quiet = FeedbackSink::new();
        assert!(wanted.before_tick(&quiet), "nothing submitted yet");
        wanted.pixels_queued(&quiet);
        assert!(!wanted.before_tick(&quiet));
        assert!(!wanted.before_tick(&quiet), "and stays usable");
    }

    #[test]
    fn a_dropped_verdict_asks_for_pixels_until_they_are_queued() {
        let wanted = PixelsWanted::new();
        let quiet = FeedbackSink::new();
        wanted.pixels_queued(&quiet);
        let compared = verdicts(&[FeedbackKind::Saturated, FeedbackKind::Dirty(vec![1])]);
        assert!(!wanted.after(&compared), "a compared frame is a screen");

        let dropped = verdicts(&[FeedbackKind::Dirty(vec![1]), FeedbackKind::Dropped]);
        assert!(wanted.after(&dropped));
        assert!(wanted.before_tick(&quiet), "until pixels are queued");
        wanted.pixels_queued(&quiet);
        assert!(!wanted.before_tick(&quiet));
    }

    /// A verdict read after the pixels frame was queued is about it, not
    /// about a frame it replaced.
    #[test]
    fn a_verdict_after_queued_pixels_asks_again() {
        let wanted = PixelsWanted::new();
        wanted.pixels_queued(&FeedbackSink::new());
        assert!(wanted.after(&verdicts(&[FeedbackKind::Dropped])));
    }

    #[test]
    fn an_unchanged_tick_carries_no_pixels() {
        let tick = unchanged_tick(640, 480, 7);
        assert_eq!((tick.width, tick.height, tick.timestamp_us), (640, 480, 7));
        assert_eq!(tick.content, Content::Unchanged);
        assert!(tick.pixels.is_empty());
        assert_eq!(tick.damage, FrameDamage::Unknown);
    }

    #[test]
    fn try_submit_unchanged_rejects_bad_arguments_before_the_handle_is_used() {
        let bogus = std::ptr::NonNull::<FfiHandle>::dangling().as_ptr();
        // SAFETY: each call fails its argument check and returns before the
        // dangling handle is read.
        unsafe {
            assert_eq!(
                gf_server_try_submit_unchanged(std::ptr::null_mut(), 1, 1, 0),
                -1
            );
            assert_eq!(gf_server_try_submit_unchanged(bogus, 0, 1, 0), -1);
            assert_eq!(gf_server_try_submit_unchanged(bogus, 1, 0, 0), -1);
            assert_eq!(
                gf_server_try_submit_unchanged(bogus, MAX_FRAME_DIM + 1, 1, 0),
                -1
            );
            assert_eq!(
                gf_server_try_submit_unchanged(bogus, 1, MAX_FRAME_DIM + 1, 0),
                -1
            );
        }
    }

    /// `frame_of`, sized as a caller built against the second version.
    fn frame_v2_of(px: &[u8; 16], width: u32, height: u32, stride: u32) -> GfFrame {
        GfFrame {
            struct_size: std::mem::offset_of!(GfFrame, dmabuf) as u32,
            ..frame_of(px, width, height, stride)
        }
    }

    /// The submission `gf_server_try_submit_frame` would queue for `frame`.
    fn submission(frame: &GfFrame) -> Option<FrameSubmission> {
        let f = parse(frame)?;
        // SAFETY: the tests build `frame` over arrays that outlive it:
        // `pixels` over `stride * height` bytes, `damage` over
        // `damage_count` rectangles.
        Some(unsafe { submission_of(&f, None) })
    }

    fn hinted_tiles(damage: &FrameDamage, tiles: usize) -> Option<Vec<usize>> {
        match damage {
            FrameDamage::Unknown => None,
            FrameDamage::Tiles { hint, verify } => {
                assert!((0..tiles).all(|i| !verify.get(i)));
                Some((0..tiles).filter(|&i| hint.get(i)).collect())
            }
        }
    }

    #[test]
    fn a_frame_without_damage_is_compared_whole() {
        let px = [7u8; 16];
        for f in [frame_of(&px, 2, 2, 8), frame_v2_of(&px, 2, 2, 8)] {
            let s = submission(&f).unwrap();
            assert_eq!(s.content, Content::Pixels);
            assert_eq!(s.damage, FrameDamage::Unknown);
            assert_eq!(&s.pixels[..], &px[..]);
        }
    }

    /// The first version ends in padding its callers never wrote: what sits
    /// there, and beyond the struct they passed, must not be read as the
    /// later fields.
    #[test]
    fn a_first_version_frame_ignores_the_later_fields() {
        let px = [7u8; 16];
        let mut f = frame_of(&px, 2, 2, 8);
        f.struct_size = GF_FRAME_V1_SIZE.next_multiple_of(align_of::<GfFrame>()) as u32;
        f.damage = std::ptr::NonNull::dangling().as_ptr();
        f.damage_count = u32::MAX;
        assert_eq!(submission(&f).unwrap().damage, FrameDamage::Unknown);
    }

    #[test]
    fn damage_rectangles_become_the_tiles_they_touch() {
        // 3 x 2 tiles; only the grid matters here, so the 16 bytes of pixels
        // stand for a frame the parser is not asked to accept.
        let rects = [
            GfRect {
                x: 40,
                y: 10,
                width: 4,
                height: 4,
            },
            GfRect {
                x: 90,
                y: 60,
                width: 500,
                height: 500,
            },
        ];
        let f = ParsedFrame {
            width: 96,
            height: 64,
            stride: 96 * 4,
            pixels: std::ptr::NonNull::dangling().as_ptr(),
            timestamp_us: 0,
            len: 0,
            damage: Some((rects.as_ptr(), rects.len())),
            dmabuf: None,
            input_echo: None,
        };
        // SAFETY: `len` is zero, for which a dangling non-null pointer is a
        // valid slice, and `rects` holds the two rectangles the count names.
        let s = unsafe { submission_of(&f, None) };
        assert_eq!(hinted_tiles(&s.damage, 6), Some(vec![1, 5]));
    }

    #[test]
    fn no_rectangle_with_a_damage_pointer_is_no_damage() {
        let px = [7u8; 16];
        let mut f = frame_v2_of(&px, 2, 2, 8);
        f.damage = std::ptr::NonNull::dangling().as_ptr();
        let s = submission(&f).unwrap();
        assert_eq!(s.content, Content::Pixels);
        assert_eq!(hinted_tiles(&s.damage, 1), Some(vec![]));
    }

    #[test]
    fn parse_frame_rejects_an_absurd_rectangle_count() {
        let px = [7u8; 16];
        let mut f = frame_v2_of(&px, 2, 2, 8);
        f.damage = std::ptr::NonNull::dangling().as_ptr();
        f.damage_count = MAX_DAMAGE_RECTS + 1;
        assert!(parse(&f).is_none());
    }

    /// `parse_frame` of a whole `GfFrame`, whatever `struct_size` it claims
    /// up to its own size.
    fn parse(frame: &GfFrame) -> Option<ParsedFrame> {
        assert!(frame.struct_size as usize <= size_of::<GfFrame>());
        // SAFETY: a reference is readable for `size_of::<GfFrame>()` bytes,
        // which the assert shows covers `struct_size`.
        unsafe { parse_frame(frame) }
    }

    #[test]
    fn parse_frame_accepts_the_first_version_size_and_larger() {
        let px = [0u8; 16];
        let f = parse(&frame_of(&px, 2, 2, 8)).unwrap();
        assert_eq!(
            (f.width, f.height, f.stride, f.len, f.timestamp_us),
            (2, 2, 8, 16, 9)
        );
        assert!(f.damage.is_none());

        #[repr(C)]
        struct Larger {
            v1: GfFrame,
            later_field: [u8; 64],
        }
        let mut larger = Larger {
            v1: frame_of(&px, 2, 2, 8),
            later_field: [0xAA; 64],
        };
        larger.v1.struct_size = size_of::<Larger>() as u32;
        // SAFETY: `larger.v1` is the first field of a `repr(C)` struct of
        // `struct_size` bytes, all of them initialised.
        assert!(unsafe { parse_frame(&larger.v1) }.is_some());
    }

    #[test]
    fn parse_frame_rejects_a_short_struct_without_reading_on() {
        let only_the_size: Box<u64> = Box::new(4);
        let p = Box::into_raw(only_the_size).cast::<GfFrame>();
        // SAFETY: `p` is readable for the 8 bytes of the `u64`, more than the
        // `struct_size` of 4 it holds, and `parse_frame` reads only that
        // field before refusing; the box is then rebuilt from its own pointer.
        unsafe {
            assert!(parse_frame(p).is_none());
            drop(Box::from_raw(p.cast::<u64>()));
        }
        let px = [0u8; 16];
        let mut f = frame_of(&px, 2, 2, 8);
        f.struct_size = (GF_FRAME_V1_SIZE - 1) as u32;
        assert!(parse(&f).is_none());
    }

    #[test]
    fn parse_frame_rejects_null_pixels_and_bad_geometry() {
        let px = [0u8; 16];
        let mut f = frame_of(&px, 2, 2, 8);
        f.pixels = std::ptr::null();
        assert!(parse(&f).is_none());
        assert!(parse(&frame_of(&px, 0, 2, 8)).is_none());
        assert!(parse(&frame_of(&px, 2, 2, 7)).is_none());
        assert!(parse(&frame_of(&px, MAX_FRAME_DIM + 1, 2, u32::MAX)).is_none());
    }

    // ── dmabuf frames ────────────────────────────────────────────────────

    /// A descriptor of `len` bytes standing in for a dmabuf: nothing here
    /// reads it.
    fn memfd(len: usize) -> OwnedFd {
        use std::os::fd::FromRawFd;
        // SAFETY: plain libc calls; the name is a NUL-terminated literal, and
        // the descriptor is owned here once `memfd_create` succeeded.
        unsafe {
            let fd = libc::memfd_create(c"gf-capi-dmabuf".as_ptr(), 0);
            assert!(fd >= 0, "memfd_create");
            assert_eq!(libc::ftruncate(fd, len as i64), 0);
            OwnedFd::from_raw_fd(fd)
        }
    }

    /// The embedder's `release`: counts its calls in the `AtomicU32` that
    /// `user_data` points to.
    unsafe extern "C" fn count_release(user_data: *mut c_void) {
        // SAFETY: every test passes a pointer to an `AtomicU32` that outlives
        // the frames it submits.
        unsafe { &*user_data.cast::<AtomicU32>() }.fetch_add(1, AtomicOrdering::SeqCst);
    }

    fn dmabuf_of(fd: &OwnedFd, released: &AtomicU32) -> GfDmabuf {
        use std::os::fd::AsRawFd;
        GfDmabuf {
            struct_size: size_of::<GfDmabuf>() as u32,
            fd: fd.as_raw_fd(),
            release: Some(count_release),
            user_data: std::ptr::from_ref(released).cast_mut().cast(),
        }
    }

    /// A 2x2 frame that is `dmabuf`, with no pixels.
    fn dmabuf_frame(dmabuf: &GfDmabuf) -> GfFrame {
        GfFrame {
            struct_size: size_of::<GfFrame>() as u32,
            width: 2,
            height: 2,
            stride: 8,
            pixels: std::ptr::null(),
            timestamp_us: 9,
            damage: std::ptr::null(),
            damage_count: 0,
            dmabuf,
            input_echo: 0,
            has_input_echo: false,
        }
    }

    /// The server's frame queue (two slots), without the server.
    struct TestQueue(tokio::sync::mpsc::Sender<FrameSubmission>);

    impl FrameQueue for TestQueue {
        fn try_submit(
            &self,
            make_frame: impl FnOnce() -> FrameSubmission,
        ) -> Result<(), TrySubmitError> {
            use tokio::sync::mpsc::error::TrySendError;
            match self.0.try_reserve() {
                Ok(permit) => {
                    permit.send(make_frame());
                    Ok(())
                }
                Err(TrySendError::Full(())) => Err(TrySubmitError::Full),
                Err(TrySendError::Closed(())) => Err(TrySubmitError::Closed),
            }
        }
    }

    fn test_queue() -> (
        TestQueue,
        tokio::sync::mpsc::Receiver<FrameSubmission>,
        Arc<AtomicBool>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        (TestQueue(tx), rx, Arc::new(AtomicBool::new(false)))
    }

    /// What `gf_server_try_submit_frame` returns for `frame` on `queue`.
    fn try_submit(frame: &GfFrame, refused: &Arc<AtomicBool>, queue: &TestQueue) -> i32 {
        let Some(f) = parse(frame) else {
            return -1;
        };
        // SAFETY: the tests build `frame` over pixels and descriptors that
        // outlive the call.
        unsafe { try_queue(&f, refused, queue) }
    }

    fn releases(released: &AtomicU32) -> u32 {
        released.load(AtomicOrdering::SeqCst)
    }

    #[test]
    fn a_dmabuf_frame_needs_no_pixels_and_a_pixels_frame_does() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let f = parse(&dmabuf_frame(&dmabuf)).unwrap();
        assert!(f.pixels.is_null());
        assert!(f.dmabuf.is_some());

        let mut no_dmabuf = dmabuf_frame(&dmabuf);
        no_dmabuf.dmabuf = std::ptr::null();
        assert!(parse(&no_dmabuf).is_none());
        // Parsing takes nothing: no release for a frame never queued.
        assert_eq!(releases(&released), 0);
    }

    #[test]
    fn parse_frame_rejects_a_short_or_descriptorless_dmabuf() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let mut dmabuf = dmabuf_of(&fd, &released);
        dmabuf.struct_size -= 1;
        assert!(parse(&dmabuf_frame(&dmabuf)).is_none());
        let mut dmabuf = dmabuf_of(&fd, &released);
        dmabuf.fd = -1;
        assert!(parse(&dmabuf_frame(&dmabuf)).is_none());
        // The geometry rules are those of a pixels frame.
        let dmabuf = dmabuf_of(&fd, &released);
        let mut frame = dmabuf_frame(&dmabuf);
        frame.stride = 7;
        assert!(parse(&frame).is_none());
        assert_eq!(releases(&released), 0);
    }

    /// A caller built against the first or second header never set `dmabuf`:
    /// whatever lies after its struct is not read, and its pixels are queued.
    #[test]
    fn an_older_struct_size_is_a_pixels_frame_whatever_follows_it() {
        let px = [7u8; 16];
        let (queue, mut rx, refused) = test_queue();
        for struct_size in [
            GF_FRAME_V1_SIZE,
            GF_FRAME_V2_SIZE,
            std::mem::offset_of!(GfFrame, dmabuf),
        ] {
            let frame = GfFrame {
                struct_size: struct_size as u32,
                // Not a `GfDmabuf`: reading it would fault.
                dmabuf: std::ptr::NonNull::dangling().as_ptr(),
                ..frame_of(&px, 2, 2, 8)
            };
            assert_eq!(try_submit(&frame, &refused, &queue), 0);
            let queued = rx.try_recv().expect("queued");
            assert!(queued.dmabuf_fd.is_none());
            assert_eq!(&queued.pixels[..], &px[..]);
        }
    }

    #[test]
    fn a_queued_dmabuf_is_released_once_when_its_frame_is_dropped() {
        use std::os::fd::AsFd;
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let (queue, mut rx, refused) = test_queue();
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        assert_eq!(releases(&released), 0);

        let queued = rx.try_recv().expect("queued");
        assert_eq!(
            (
                queued.width,
                queued.height,
                queued.stride,
                queued.timestamp_us
            ),
            (2, 2, 8, 9)
        );
        assert!(queued.pixels.is_empty());
        assert!(queued.content == Content::Pixels);
        assert!(matches!(queued.damage, FrameDamage::Unknown));
        // The library reads its own descriptor: the caller may close its own.
        let library_fd = queued.dmabuf_fd.as_ref().expect("a dmabuf").as_fd();
        assert_ne!(
            std::os::fd::AsRawFd::as_raw_fd(&library_fd),
            std::os::fd::AsRawFd::as_raw_fd(&fd)
        );
        drop(fd);
        assert_eq!(releases(&released), 0);

        // The library is done with the frame.
        drop(queued);
        assert_eq!(releases(&released), 1);
        drop(rx);
        drop(queue);
        assert_eq!(releases(&released), 1);
    }

    /// The same buffer submitted twice is two frames, with a release each.
    #[test]
    fn each_queued_submission_of_a_dmabuf_has_its_own_release() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let (queue, mut rx, refused) = test_queue();
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        drop(rx.try_recv().expect("first"));
        assert_eq!(releases(&released), 1);
        drop(rx.try_recv().expect("second"));
        assert_eq!(releases(&released), 2);
    }

    #[test]
    fn a_dmabuf_without_release_is_queued() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let mut dmabuf = dmabuf_of(&fd, &released);
        dmabuf.release = None;
        let (queue, mut rx, refused) = test_queue();
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        drop(rx.try_recv().expect("queued"));
        assert_eq!(releases(&released), 0);
    }

    /// Only a `0` owes a release: a full queue, a server that shut down and
    /// a bad frame keep nothing, so they must call nothing, ever.
    #[test]
    fn a_dmabuf_that_is_not_queued_is_never_released() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let (queue, rx, refused) = test_queue();
        let px = [0u8; 16];
        // Two pixels frames fill the queue.
        assert_eq!(try_submit(&frame_of(&px, 2, 2, 8), &refused, &queue), 0);
        assert_eq!(try_submit(&frame_of(&px, 2, 2, 8), &refused, &queue), 0);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 1);

        let mut bad = dmabuf_of(&fd, &released);
        bad.struct_size = 4;
        assert_eq!(try_submit(&dmabuf_frame(&bad), &refused, &queue), -1);

        drop(rx);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), -1);
        drop(queue);
        assert_eq!(releases(&released), 0);
    }

    /// A descriptor that is not open cannot be duplicated: an error, with
    /// nothing queued.
    #[test]
    fn a_dmabuf_whose_descriptor_is_closed_is_an_error() {
        let released = AtomicU32::new(0);
        let (queue, mut rx, refused) = test_queue();
        let fd = memfd(16);
        let mut dmabuf = dmabuf_of(&fd, &released);
        // A number no descriptor of this process has.
        dmabuf.fd = i32::MAX;
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), -1);
        assert!(rx.try_recv().is_err());
        assert_eq!(releases(&released), 0);
    }

    /// `3` tells the embedder to go back to pixels: for a buffer the GPU
    /// import cannot take, and for every dmabuf once the GPU refused one.
    /// Before the queue is looked at, so the answer does not depend on it.
    #[test]
    fn a_dmabuf_the_gpu_cannot_take_asks_for_pixels_and_is_not_released() {
        let released = AtomicU32::new(0);
        let (queue, mut rx, refused) = test_queue();

        // 2x2 at a stride of 12 needs 20 bytes: the last row is not padded.
        let padded = |dmabuf: &GfDmabuf| GfFrame {
            stride: 12,
            ..dmabuf_frame(dmabuf)
        };
        let small = memfd(19);
        let dmabuf = dmabuf_of(&small, &released);
        assert_eq!(try_submit(&padded(&dmabuf), &refused, &queue), 3);
        let exact = memfd(20);
        let dmabuf = dmabuf_of(&exact, &released);
        assert_eq!(try_submit(&padded(&dmabuf), &refused, &queue), 0);
        drop(rx.try_recv().expect("queued"));
        assert_eq!(releases(&released), 1);

        // A stride that is not a whole number of pixels.
        let fd = memfd(64);
        let dmabuf = dmabuf_of(&fd, &released);
        let mut frame = dmabuf_frame(&dmabuf);
        frame.stride = 10;
        assert_eq!(try_submit(&frame, &refused, &queue), 3);

        // A descriptor with no size (a socket) is no dmabuf.
        let (socket, _peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let socket = OwnedFd::from(socket);
        let dmabuf = dmabuf_of(&socket, &released);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 3);

        // The frame thread saw the GPU refuse an import.
        let dmabuf = dmabuf_of(&fd, &released);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        let queued = rx.try_recv().expect("queued");
        refused.store(true, AtomicOrdering::Release);
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 3);
        // Pixels still go through.
        let px = [0u8; 16];
        assert_eq!(try_submit(&frame_of(&px, 2, 2, 8), &refused, &queue), 0);
        drop(queued);
        assert_eq!(releases(&released), 2);
        assert!(rx.try_recv().expect("the pixels frame").dmabuf_fd.is_none());
        assert!(rx.try_recv().is_err());
    }

    /// The offset of a dmabuf is shared with the caller's descriptor: the
    /// size check leaves it at the start, where a reader expects it.
    #[test]
    fn the_size_check_leaves_the_callers_offset_at_the_start() {
        use std::os::fd::AsRawFd;
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let (queue, _rx, refused) = test_queue();
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        // SAFETY: plain `lseek` on a descriptor this test owns.
        assert_eq!(unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_CUR) }, 0);
    }

    /// `gf_server_destroy` with a dmabuf still queued: the queue lives in a
    /// task of the runtime, as the server's does in its event loop, and
    /// dropping the runtime drops it and joins the thread that does, so the
    /// release has run by the time the teardown returns.
    #[test]
    fn tear_down_releases_a_dmabuf_that_is_still_queued() {
        let (fd, released) = (memfd(16), AtomicU32::new(0));
        let dmabuf = dmabuf_of(&fd, &released);
        let (queue, rx, refused) = test_queue();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        // An event loop that never takes the frame.
        runtime.spawn(async move {
            let _rx = rx;
            std::future::pending::<()>().await;
        });
        assert_eq!(try_submit(&dmabuf_frame(&dmabuf), &refused, &queue), 0);
        assert_eq!(releases(&released), 0);
        tear_down(queue, runtime, None);
        assert_eq!(releases(&released), 1);
    }

    #[test]
    fn server_new_rejects_null_strings() {
        let s = c"x".as_ptr();
        let n = std::ptr::null();
        // SAFETY: every call has a null among its arguments and returns at the
        // null check before dereferencing any of them; the non-null ones point
        // at a `'static` NUL-terminated C-string literal.
        unsafe {
            assert!(gf_server_new(n, s, s).is_null());
            assert!(gf_server_new(s, n, s).is_null());
            assert!(gf_server_new(s, s, n).is_null());
        }
    }

    /// A panic inside an FFI body must come back as the error value, not abort.
    #[test]
    fn caught_panic_maps_to_error_value() {
        let r = guarded(-1, || -> i32 { panic!("boom") });
        assert_eq!(r, -1);
    }

    /// A C embedder with no handle must be told "no consumer", not crash.
    #[test]
    fn connected_session_count_of_null_is_zero() {
        assert_eq!(
            // SAFETY: a null handle is the documented "no handle" input, and
            // the function returns at its null check without dereferencing it.
            unsafe { gf_server_connected_session_count(std::ptr::null_mut()) },
            0
        );
    }

    /// The null check has to come *before* the wait, not after. A caller that
    /// passes a null handle (or one whose `gf_server_new` returned null and
    /// went unchecked) must get the terminal -1 immediately. Reorder the two
    /// and this call blocks the thread forever on a channel that does not
    /// exist -- a hang with no log line, which is the single worst failure
    /// mode this FFI can have. `timeout_ms` is 0 here, the
    /// wait-indefinitely value, precisely so the test hangs rather than
    /// passing by luck if the order is ever broken.
    #[test]
    fn wait_for_client_rejects_null_without_blocking() {
        assert_eq!(
            // SAFETY: a null handle is the documented "no handle" input, and
            // the function returns at its null check without dereferencing it.
            unsafe { gf_server_wait_for_client(std::ptr::null_mut(), 0) },
            -1
        );
    }

    /// What the C callbacks below recorded, in call order.
    #[derive(Default)]
    struct Recorded {
        calls: std::sync::Mutex<Vec<String>>,
        set_output_rc: std::sync::atomic::AtomicI32,
    }

    impl Recorded {
        fn push(user_data: *mut c_void, call: String) {
            // SAFETY: `push` is private to these tests and called only from
            // the `rec_*` callbacks, which every test registers with
            // `user_data` set to a live `Recorded` that the test owns and keeps
            // alive for all calls. Only a shared reference is taken, and every
            // field is a `Mutex` or an atomic.
            let this = unsafe { &*(user_data as *const Recorded) };
            this.calls.lock().unwrap().push(call);
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    unsafe extern "C" fn rec_pointer_move(u: *mut c_void, x: i16, y: i16) {
        Recorded::push(u, format!("move {x} {y}"));
    }
    unsafe extern "C" fn rec_pointer_button(u: *mut c_void, x: i16, y: i16, b: u8, down: bool) {
        Recorded::push(u, format!("button {x} {y} {b} {down}"));
    }
    unsafe extern "C" fn rec_wheel(u: *mut c_void, dx: i16, dy: i16) {
        Recorded::push(u, format!("wheel {dx} {dy}"));
    }
    unsafe extern "C" fn rec_key(u: *mut c_void, keysym: u32, down: bool) {
        Recorded::push(u, format!("key {keysym:#x} {down}"));
    }
    unsafe extern "C" fn rec_release_held(u: *mut c_void) {
        Recorded::push(u, "release_held".into());
    }
    unsafe extern "C" fn rec_set_output(u: *mut c_void, w: u16, h: u16, s: u16) -> i32 {
        Recorded::push(u, format!("set_output {w} {h} {s}"));
        // SAFETY: as in `Recorded::push`: `u` is the live `Recorded` the test
        // registered as `user_data`, used through a shared reference.
        let this = unsafe { &*(u as *const Recorded) };
        this.set_output_rc.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn input_callbacks(rec: &Recorded) -> GfInputCallbacks {
        GfInputCallbacks {
            user_data: rec as *const Recorded as *mut c_void,
            pointer_move: Some(rec_pointer_move),
            pointer_button: Some(rec_pointer_button),
            wheel: Some(rec_wheel),
            key: Some(rec_key),
            release_held: Some(rec_release_held),
        }
    }

    fn display_callbacks(rec: &Recorded) -> GfDisplayCallbacks {
        GfDisplayCallbacks {
            user_data: rec as *const Recorded as *mut c_void,
            ceiling_width: 3840,
            ceiling_height: 2160,
            set_output: Some(rec_set_output),
        }
    }

    #[test]
    fn input_adapter_forwards_each_call_with_its_arguments() {
        let rec = Recorded::default();
        let injector = CInputInjector::from_c(&input_callbacks(&rec)).unwrap();
        injector.pointer_move(-3, 7);
        injector.pointer_button(10, 20, 3, true);
        injector.wheel(-2, 5);
        injector.key(0xff0d, false);
        injector.release_held();
        assert_eq!(
            rec.calls(),
            [
                "move -3 7",
                "button 10 20 3 true",
                "wheel -2 5",
                "key 0xff0d false",
                "release_held",
            ]
        );
    }

    #[test]
    fn input_adapter_without_release_held_ignores_it() {
        let rec = Recorded::default();
        let mut c = input_callbacks(&rec);
        c.release_held = None;
        CInputInjector::from_c(&c).unwrap().release_held();
        assert!(rec.calls().is_empty());
    }

    #[test]
    fn input_adapter_needs_every_required_callback() {
        let rec = Recorded::default();
        let mut c = input_callbacks(&rec);
        c.pointer_move = None;
        assert!(CInputInjector::from_c(&c).is_none());
        let mut c = input_callbacks(&rec);
        c.pointer_button = None;
        assert!(CInputInjector::from_c(&c).is_none());
        let mut c = input_callbacks(&rec);
        c.wheel = None;
        assert!(CInputInjector::from_c(&c).is_none());
        let mut c = input_callbacks(&rec);
        c.key = None;
        assert!(CInputInjector::from_c(&c).is_none());
    }

    #[test]
    fn display_adapter_forwards_set_output_and_reports_the_ceiling() {
        let rec = Recorded::default();
        let ctl = CDisplayController::from_c(&display_callbacks(&rec)).unwrap();
        assert_eq!(ctl.ceiling(), (3840, 2160));
        assert_eq!(ctl.set_output(1280, 720, 1500), Ok(()));
        assert_eq!(rec.calls(), ["set_output 1280 720 1500"]);
    }

    #[test]
    fn display_adapter_maps_a_non_zero_return_to_an_error() {
        let rec = Recorded::default();
        rec.set_output_rc
            .store(-4, std::sync::atomic::Ordering::SeqCst);
        let ctl = CDisplayController::from_c(&display_callbacks(&rec)).unwrap();
        assert!(ctl.set_output(1280, 720, 1000).is_err());
    }

    #[test]
    fn display_adapter_rejects_a_null_set_output_and_a_zero_ceiling() {
        let rec = Recorded::default();
        let mut c = display_callbacks(&rec);
        c.set_output = None;
        assert!(CDisplayController::from_c(&c).is_none());
        let mut c = display_callbacks(&rec);
        c.ceiling_width = 0;
        assert!(CDisplayController::from_c(&c).is_none());
        let mut c = display_callbacks(&rec);
        c.ceiling_height = 0;
        assert!(CDisplayController::from_c(&c).is_none());
    }

    fn options(
        input: *const GfInputCallbacks,
        display: *const GfDisplayCallbacks,
    ) -> GfServerOptions {
        let s = c"x".as_ptr();
        GfServerOptions {
            struct_size: GF_SERVER_OPTIONS_V1_SIZE as u32,
            hostname: s,
            state_dir: s,
            control_url: s,
            input,
            display,
            input_stamped: std::ptr::null(),
        }
    }

    #[test]
    fn options_of_the_first_version_size_are_accepted() {
        let rec = Recorded::default();
        let (input, display) = (input_callbacks(&rec), display_callbacks(&rec));
        // SAFETY: the temporary is a whole `GfServerOptions` with
        // `struct_size` set to the first-version size, and `input` and
        // `display` point at the live locals above.
        let parsed = unsafe { parse_options(&options(&input, &display)) }.unwrap();
        assert!(parsed.input.is_some() && parsed.display.is_some());
        // SAFETY: as above, with the two callback pointers null.
        let parsed = unsafe { parse_options(&options(std::ptr::null(), std::ptr::null())) };
        let parsed = parsed.unwrap();
        assert!(parsed.input.is_none() && parsed.display.is_none());
    }

    /// A newer caller's struct, with fields after `display` this library
    /// does not know: accepted, and the extra bytes are never needed.
    #[test]
    fn options_larger_than_the_first_version_are_accepted() {
        #[repr(C)]
        struct Larger {
            v1: GfServerOptions,
            later_field: [u8; 64],
        }
        let mut larger = Larger {
            v1: options(std::ptr::null(), std::ptr::null()),
            later_field: [0xAA; 64],
        };
        larger.v1.struct_size = size_of::<Larger>() as u32;
        // SAFETY: the pointer comes from `&larger.v1`, so it may read only the
        // `size_of::<GfServerOptions>()` bytes of `v1`, not all `struct_size`
        // bytes of `Larger`. That is enough because `parse_options` reads only
        // first-version fields, which all lie in `v1`.
        let parsed = unsafe { parse_options(&larger.v1) }.unwrap();
        assert!(parsed.input.is_none());
    }

    /// A caller built against a header too old to have `display`: only the
    /// four bytes of `struct_size` exist, and nothing past them is read.
    #[test]
    fn options_smaller_than_the_first_version_are_rejected_without_reading_on() {
        let only_the_size: Box<u64> = Box::new(4);
        let p = Box::into_raw(only_the_size).cast::<GfServerOptions>();
        // SAFETY: `p` is an allocation of 8 bytes, aligned for `u64`, so the
        // four-byte `struct_size` at offset 0 is readable; `parse_options`
        // returns on the too-small size without reading further. The
        // `Box::from_raw` gives back the very pointer `Box::into_raw` made,
        // with its original type `u64`, once.
        unsafe {
            assert!(parse_options(p).is_none());
            drop(Box::from_raw(p.cast::<u64>()));
        }
        let mut o = options(std::ptr::null(), std::ptr::null());
        o.struct_size = (GF_SERVER_OPTIONS_V1_SIZE - 1) as u32;
        // SAFETY: `o` is a whole live `GfServerOptions`; the size check
        // rejects it before any other field is read.
        assert!(unsafe { parse_options(&o) }.is_none());
        o.struct_size = 0;
        // SAFETY: as above.
        assert!(unsafe { parse_options(&o) }.is_none());
    }

    unsafe extern "C" fn rec_stamped_move(u: *mut c_void, x: i16, y: i16, stamp: u32) {
        Recorded::push(u, format!("move {x} {y} stamp {stamp}"));
    }
    unsafe extern "C" fn rec_stamped_button(
        u: *mut c_void,
        x: i16,
        y: i16,
        b: u8,
        down: bool,
        stamp: u32,
    ) {
        Recorded::push(u, format!("button {x} {y} {b} {down} stamp {stamp}"));
    }
    unsafe extern "C" fn rec_stamped_wheel(u: *mut c_void, dx: i16, dy: i16, stamp: u32) {
        Recorded::push(u, format!("wheel {dx} {dy} stamp {stamp}"));
    }
    unsafe extern "C" fn rec_stamped_key(u: *mut c_void, keysym: u32, down: bool, stamp: u32) {
        Recorded::push(u, format!("key {keysym:#x} {down} stamp {stamp}"));
    }

    fn stamped_callbacks(rec: &Recorded) -> GfStampedInputCallbacks {
        GfStampedInputCallbacks {
            struct_size: GF_STAMPED_INPUT_V1_SIZE as u32,
            user_data: rec as *const Recorded as *mut c_void,
            pointer_move: Some(rec_stamped_move),
            pointer_button: Some(rec_stamped_button),
            wheel: Some(rec_stamped_wheel),
            key: Some(rec_stamped_key),
            release_held: Some(rec_release_held),
        }
    }

    /// Each event reaches the embedder with the stamp it was called with.
    #[test]
    fn stamped_callbacks_deliver_the_stamp() {
        let rec = Recorded::default();
        let cb = stamped_callbacks(&rec);
        // SAFETY: `cb` is a whole live struct with a valid size and callbacks.
        let injector = unsafe { CStampedInputInjector::from_c(&cb) }.unwrap();
        injector.pointer_move_stamped(-3, 7, 11);
        injector.pointer_button_stamped(10, 20, 3, true, 22);
        injector.wheel_stamped(-2, 5, 33);
        injector.key_stamped(0xff0d, false, 44);
        injector.release_held();
        assert_eq!(
            rec.calls(),
            [
                "move -3 7 stamp 11",
                "button 10 20 3 true stamp 22",
                "wheel -2 5 stamp 33",
                "key 0xff0d false stamp 44",
                "release_held",
            ]
        );
    }

    #[test]
    fn stamped_callbacks_need_every_required_callback_and_their_size() {
        let rec = Recorded::default();
        let mut c = stamped_callbacks(&rec);
        c.key = None;
        // SAFETY: `c` is a whole live struct, so readable for its `struct_size`.
        assert!(unsafe { CStampedInputInjector::from_c(&c) }.is_none());
        let mut c = stamped_callbacks(&rec);
        c.struct_size = (GF_STAMPED_INPUT_V1_SIZE - 1) as u32;
        // SAFETY: as above; a short size is refused before any other field is read.
        assert!(unsafe { CStampedInputInjector::from_c(&c) }.is_none());
        let mut c = stamped_callbacks(&rec);
        c.release_held = None;
        // SAFETY: as above.
        assert!(unsafe { CStampedInputInjector::from_c(&c) }.is_some());
    }

    /// `input_stamped` replaces `input` when both are set.
    #[test]
    fn stamped_callbacks_replace_the_unstamped_ones_in_the_options() {
        let rec = Recorded::default();
        let (plain, stamped) = (input_callbacks(&rec), stamped_callbacks(&rec));
        let mut o = options(&plain, std::ptr::null());
        o.input_stamped = &stamped;
        o.struct_size = GF_SERVER_OPTIONS_V2_SIZE as u32;
        // SAFETY: `o` is a whole live struct; its callback pointers point at
        // the live locals above.
        let parsed = unsafe { parse_options(&o) }.unwrap();
        parsed
            .input
            .as_ref()
            .unwrap()
            .pointer_move_stamped(1, 2, 99);
        assert_eq!(rec.calls(), ["move 1 2 stamp 99"]);
    }

    /// A caller built against the first `GfServerOptions` passes its own
    /// `sizeof`, which ends where `input_stamped` starts: whatever sits there
    /// is not read, so it keeps its unstamped callbacks.
    #[test]
    fn an_older_options_size_does_not_read_input_stamped() {
        let rec = Recorded::default();
        let plain = input_callbacks(&rec);
        let mut o = options(&plain, std::ptr::null());
        // A valid stamped struct with its own recorder: reading it would
        // route the event there, which the assertions below catch.
        let stamped_rec = Recorded::default();
        let stamped = stamped_callbacks(&stamped_rec);
        o.input_stamped = &stamped;
        for struct_size in [
            GF_SERVER_OPTIONS_V1_SIZE,
            GF_SERVER_OPTIONS_V1_SIZE.next_multiple_of(align_of::<GfServerOptions>()),
        ] {
            o.struct_size = struct_size as u32;
            // SAFETY: `o` is a whole live struct, larger than `struct_size`.
            let parsed = unsafe { parse_options(&o) }.unwrap();
            parsed.input.as_ref().unwrap().pointer_move(1, 2);
            assert_eq!(rec.calls().pop().as_deref(), Some("move 1 2"));
            assert!(
                stamped_rec.calls().is_empty(),
                "the stamped struct was read"
            );
        }
    }

    /// The first-version size is a number, not `sizeof`: appending a field
    /// must not raise the minimum a caller has to pass.
    #[test]
    fn the_minimum_sizes_do_not_follow_sizeof() {
        assert_eq!(GF_SERVER_OPTIONS_V1_SIZE, 48);
        assert_eq!(GF_SERVER_OPTIONS_V2_SIZE, 56);
        assert!(GF_SERVER_OPTIONS_V2_SIZE <= size_of::<GfServerOptions>());
        assert_eq!(GF_FRAME_V1_SIZE, 28);
        assert_eq!(
            GF_FRAME_V4_SIZE,
            std::mem::offset_of!(GfFrame, has_input_echo) + 1
        );
        assert!(GF_FRAME_V4_SIZE <= size_of::<GfFrame>());
    }

    /// `frame_of`, with the embedder naming `stamp`.
    fn frame_naming(px: &[u8; 16], stamp: u32) -> GfFrame {
        GfFrame {
            struct_size: size_of::<GfFrame>() as u32,
            input_echo: stamp,
            has_input_echo: true,
            ..frame_of(px, 2, 2, 8)
        }
    }

    #[test]
    fn a_frame_names_its_input() {
        let px = [7u8; 16];
        let s = submission(&frame_naming(&px, 0xBEEF)).unwrap();
        assert_eq!(s.input_echo, Some(0xBEEF));
        // Zero is a stamp like any other.
        assert_eq!(
            submission(&frame_naming(&px, 0)).unwrap().input_echo,
            Some(0)
        );
        // Without the flag the stamp is not read.
        let mut f = frame_naming(&px, 0xBEEF);
        f.has_input_echo = false;
        assert_eq!(submission(&f).unwrap().input_echo, None);
    }

    /// A caller built against the third header ends before the two fields;
    /// what sits after its struct says "echo this" and must be ignored.
    #[test]
    fn an_older_frame_size_does_not_read_the_echo_fields() {
        let px = [7u8; 16];
        for struct_size in [
            GF_FRAME_V1_SIZE,
            GF_FRAME_V2_SIZE,
            GF_FRAME_V3_SIZE,
            GF_FRAME_V3_SIZE.next_multiple_of(align_of::<GfFrame>()),
            std::mem::offset_of!(GfFrame, input_echo),
            std::mem::offset_of!(GfFrame, has_input_echo),
        ] {
            let mut f = frame_naming(&px, 0xBEEF);
            f.struct_size = struct_size as u32;
            assert_eq!(
                submission(&f).unwrap().input_echo,
                None,
                "struct_size {struct_size}"
            );
        }
        let mut f = frame_naming(&px, 0xBEEF);
        f.struct_size = GF_FRAME_V4_SIZE as u32;
        assert_eq!(submission(&f).unwrap().input_echo, Some(0xBEEF));
    }

    /// The same, through the queue `gf_server_try_submit_frame` uses.
    #[test]
    fn the_queued_frame_carries_the_named_input() {
        let px = [7u8; 16];
        let (queue, mut rx, refused) = test_queue();
        assert_eq!(try_submit(&frame_naming(&px, 77), &refused, &queue), 0);
        assert_eq!(rx.try_recv().expect("queued").input_echo, Some(77));
    }

    /// Records the order of drops and `release_held` calls.
    struct Step(&'static str, Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl Drop for Step {
        fn drop(&mut self) {
            self.1.lock().unwrap().push(self.0);
        }
    }

    struct ReleasingInjector(Arc<std::sync::Mutex<Vec<&'static str>>>);

    impl InputInjector for ReleasingInjector {
        fn pointer_move(&self, _: i16, _: i16) {}
        fn pointer_button(&self, _: i16, _: i16, _: u8, _: bool) {}
        fn wheel(&self, _: i16, _: i16) {}
        fn key(&self, _: u32, _: bool) {}
        fn release_held(&self) {
            self.0.lock().unwrap().push("release_held");
        }
    }

    /// `release_held` runs once, after the runtime (so after every callback
    /// thread) is gone, never before.
    #[test]
    fn tear_down_releases_once_after_the_runtime_is_dropped() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        tear_down(
            Step("server", log.clone()),
            Step("runtime", log.clone()),
            Some(Arc::new(ReleasingInjector(log.clone()))),
        );
        assert_eq!(*log.lock().unwrap(), ["server", "runtime", "release_held"]);
    }

    #[test]
    fn tear_down_without_input_callbacks_only_drops() {
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        tear_down(
            Step("server", log.clone()),
            Step("runtime", log.clone()),
            None,
        );
        assert_eq!(*log.lock().unwrap(), ["server", "runtime"]);
    }

    /// Each of these returns before any runtime or tailnet is started.
    #[test]
    fn server_new_with_options_rejects_bad_options() {
        let rec = Recorded::default();
        // SAFETY: every `options` is null or a reference to a whole live
        // `GfServerOptions` (so readable for its `struct_size`), whose callback
        // pointers are null or point at the live locals. Each call is rejected
        // by a check that runs before any string is read or any server is
        // started (null options, a short `struct_size`, a callback struct
        // `from_c` refuses, a null hostname).
        unsafe {
            assert!(gf_server_new_with_options(std::ptr::null()).is_null());

            let mut o = options(std::ptr::null(), std::ptr::null());
            o.struct_size = (GF_SERVER_OPTIONS_V1_SIZE - 1) as u32;
            assert!(gf_server_new_with_options(&o).is_null());

            let mut input = input_callbacks(&rec);
            input.key = None;
            assert!(gf_server_new_with_options(&options(&input, std::ptr::null())).is_null());

            let mut display = display_callbacks(&rec);
            display.set_output = None;
            assert!(gf_server_new_with_options(&options(std::ptr::null(), &display)).is_null());

            let mut o = options(std::ptr::null(), std::ptr::null());
            o.hostname = std::ptr::null();
            assert!(gf_server_new_with_options(&o).is_null());
        }
        assert!(rec.calls().is_empty());
    }

    /// What a test callback received: level, target, message.
    type LoggedRecord = (u32, String, String);

    /// `user_data` of the test callbacks: where they append.
    type LogSink = std::sync::Mutex<Vec<LoggedRecord>>;

    unsafe extern "C" fn collect_log(
        user_data: *mut c_void,
        level: u32,
        target: *const c_char,
        message: *const c_char,
    ) {
        // SAFETY: every test passes a `&'static LogSink` as `user_data`, and
        // the layer passes NUL-terminated strings valid during the call.
        let (sink, target, message) = unsafe {
            (
                &*user_data.cast::<LogSink>(),
                CStr::from_ptr(target),
                CStr::from_ptr(message),
            )
        };
        sink.lock().unwrap_or_else(|e| e.into_inner()).push((
            level,
            target.to_str().unwrap().to_owned(),
            message.to_str().unwrap().to_owned(),
        ));
    }

    /// A slot, and where its test callback appends, that live for the rest of
    /// the process.
    fn leaked_slot_and_sink() -> (&'static LogSlot, &'static LogSink) {
        (
            Box::leak(Box::new(LogSlot::new())),
            Box::leak(Box::default()),
        )
    }

    fn collecting(sink: &'static LogSink) -> LogDestination {
        LogDestination {
            callback: collect_log,
            user_data: std::ptr::from_ref(sink).cast_mut().cast::<c_void>(),
        }
    }

    /// Run `emit` under a subscriber local to this thread (so it cannot meet
    /// the process-global one of the `log_callback` integration test) that
    /// reads `slot`.
    fn emit_under(slot: &'static LogSlot, emit: impl FnOnce()) {
        tracing::subscriber::with_default(log_callback_subscriber(slot), emit);
    }

    /// Run `emit` with a collecting destination at `max_level` and return what
    /// the callback received.
    fn logged_by(max_level: u32, emit: impl FnOnce()) -> Vec<LoggedRecord> {
        let (slot, sink) = leaked_slot_and_sink();
        assert!(slot.install(collecting(sink), max_level, || true));
        emit_under(slot, emit);
        std::mem::take(&mut *sink.lock().unwrap())
    }

    #[test]
    fn log_levels_map_both_ways() {
        let levels = [
            (Level::ERROR, 1, LevelFilter::ERROR),
            (Level::WARN, 2, LevelFilter::WARN),
            (Level::INFO, 3, LevelFilter::INFO),
            (Level::DEBUG, 4, LevelFilter::DEBUG),
            (Level::TRACE, 5, LevelFilter::TRACE),
        ];
        for (level, number, filter) in levels {
            assert_eq!(log_level_number(&level), number);
            assert!(is_log_level(number));
            assert_eq!(log_level_filter(number), filter);
        }
        assert_eq!(log_level_filter(0), LevelFilter::OFF);
        assert!(!is_log_level(0));
        assert!(!is_log_level(6));
        assert!(!is_log_level(u32::MAX));
    }

    #[test]
    fn log_c_string_replaces_interior_nul() {
        assert_eq!(log_c_string("plain").to_str().unwrap(), "plain");
        assert_eq!(
            log_c_string("a\0b\0").to_str().unwrap(),
            "a\u{FFFD}b\u{FFFD}"
        );
        assert_eq!(log_c_string("").to_bytes(), b"");
    }

    #[test]
    fn log_line_is_the_message_then_its_fields() {
        let records = logged_by(5, || {
            tracing::info!(target: "gf_test", frames = 3, kind = "flip", "classifier flipped");
            tracing::warn!(target: "gf_test", "bare");
            tracing::info!(target: "gf_test", "nul \0 inside");
            tracing::info!(target: "gf_test", port = 443);
            tracing::info!(target: "gf_test", message = "as str", extra = "q");
        });
        let expected = [
            (3, "gf_test", "classifier flipped frames=3 kind=\"flip\""),
            (2, "gf_test", "bare"),
            (3, "gf_test", "nul \u{FFFD} inside"),
            (3, "gf_test", "port=443"),
            (3, "gf_test", "as str extra=\"q\""),
        ];
        let got: Vec<_> = records
            .iter()
            .map(|(l, t, m)| (*l, t.as_str(), m.as_str()))
            .collect();
        assert_eq!(got, expected);
    }

    #[derive(Debug)]
    struct Outer(Inner);
    #[derive(Debug)]
    struct Inner;

    impl std::fmt::Display for Outer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("outer failed")
        }
    }

    impl std::fmt::Display for Inner {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("inner cause")
        }
    }

    impl std::error::Error for Inner {}

    impl std::error::Error for Outer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            Some(&self.0)
        }
    }

    #[test]
    fn log_line_prints_an_error_with_its_sources() {
        let records = logged_by(5, || {
            let e = Outer(Inner);
            tracing::warn!(target: "gf_test", err = &e as &(dyn std::error::Error + 'static), "refused");
        });
        assert_eq!(records[0].2, "refused err=outer failed: inner cause");
    }

    #[test]
    fn log_callback_drops_records_above_max_level() {
        let records = logged_by(3, || {
            tracing::error!(target: "gf_test", "e");
            tracing::info!(target: "gf_test", "i");
            tracing::debug!(target: "gf_test", "d");
            tracing::trace!(target: "gf_test", "t");
        });
        let levels: Vec<u32> = records.iter().map(|r| r.0).collect();
        assert_eq!(levels, [1, 3]);
    }

    #[test]
    fn log_slot_installs_one_destination_until_cleared() {
        let (slot, sink) = leaked_slot_and_sink();
        let other_sink: &'static LogSink = Box::leak(Box::default());
        assert_eq!(slot.clear(), 0, "clearing an empty slot succeeds");
        assert!(slot.install(collecting(sink), 3, || true));
        assert!(
            !slot.install(collecting(other_sink), 5, || true),
            "no silent replacement"
        );

        emit_under(slot, || {
            tracing::info!(target: "gf_test", "first");
            tracing::debug!(target: "gf_test", "above the level");
        });
        assert_eq!(slot.clear(), 0);
        assert_eq!(slot.clear(), 0, "clearing twice succeeds");
        emit_under(
            slot,
            || tracing::error!(target: "gf_test", "after the clear"),
        );

        assert!(slot.install(collecting(other_sink), 5, || true));
        emit_under(slot, || {
            tracing::debug!(target: "gf_test", "second");
        });

        let first = std::mem::take(&mut *sink.lock().unwrap());
        let second = std::mem::take(&mut *other_sink.lock().unwrap());
        assert_eq!(first, [(3, "gf_test".to_owned(), "first".to_owned())]);
        assert_eq!(second, [(4, "gf_test".to_owned(), "second".to_owned())]);
    }

    #[test]
    fn log_slot_installs_nothing_when_the_subscriber_cannot_be_set() {
        let (slot, sink) = leaked_slot_and_sink();
        assert!(!slot.install(collecting(sink), 3, || false));
        assert!(slot.destination.read().unwrap().is_none());
        assert_eq!(slot.max_level.load(AtomicOrdering::Acquire), 0);
    }

    #[test]
    fn log_slot_refuses_to_wait_for_the_callback_it_runs_in() {
        let (slot, sink) = leaked_slot_and_sink();
        assert!(slot.install(collecting(sink), 3, || true));
        IN_LOG_CALLBACK.with(|inside| inside.set(true));
        let cleared = slot.clear();
        let reinstalled = slot.install(collecting(sink), 3, || true);
        IN_LOG_CALLBACK.with(|inside| inside.set(false));
        assert_eq!(cleared, -1);
        assert!(!reinstalled);
        assert!(slot.destination.read().unwrap().is_some());
        assert_eq!(slot.max_level.load(AtomicOrdering::Acquire), 3);
    }

    #[test]
    fn gf_log_set_callback_rejects_bad_arguments() {
        let user_data = std::ptr::null_mut();
        assert_eq!(gf_log_set_callback(None, user_data, 3), -1);
        assert_eq!(gf_log_set_callback(Some(collect_log), user_data, 0), -1);
        assert_eq!(gf_log_set_callback(Some(collect_log), user_data, 6), -1);
    }
}
