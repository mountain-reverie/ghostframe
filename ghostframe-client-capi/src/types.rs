// SPDX-License-Identifier: MIT OR Apache-2.0
//! `#[repr(C)]` types making up the ABI surface. Every type here is exactly
//! what cbindgen turns into `include/ghostframe_client.h`; see that
//! generated header for the authoritative C-side shape (field order and
//! padding are whatever cbindgen chose, not necessarily this file's
//! declaration order after alignment).
//!
//! ## ABI rules (revision 1, [`crate::GF_ABI_VERSION`])
//!
//! - Enums are `#[repr(u32)]`: cbindgen emits `typedef uint32_t X;` plus
//!   constants, so a struct field has a fixed 32-bit width whatever
//!   `-fshort-enums` says. An enum never appears as a field the CALLER fills in
//!   (an out-of-range value in a Rust enum is undefined behaviour); an input
//!   that selects among values would be a plain `u32` here.
//! - Structs that cross the boundary start with `uint32_t struct_size` and only
//!   ever grow at the end. See `crate::abi` for how it is checked.
//! - A flag the caller fills in is a `u8` (nonzero means true), not `bool`: a
//!   `bool` byte other than 0 or 1 is undefined behaviour to read in Rust. The
//!   same goes for a flag parameter (`gf_client_push_key`'s `down`).
//! - A later revision adds fields at or after the `sizeof` of the previous
//!   revision, never in the tail padding of this one: padding is not
//!   initialised by a caller that did not zero its struct, and a field there
//!   would be read as garbage (or, by an older library, ignored without the
//!   zero-tail check noticing). The layout check `ci/c-header-layout.c` pins
//!   today's sizes for that reason.
//! - A caller zeroes the whole struct before filling an input struct
//!   (`memset`, or `= {0}`), so a newer header's unknown tail is zero.
//! - `struct_size` is at least revision 1's and at most 4096 bytes in every
//!   struct, a bound that is part of the ABI: a larger claim is refused as an
//!   uninitialised size rather than read.
//! - An output struct's `struct_size` is rewritten with the number of bytes the
//!   library wrote (the smaller of the caller's size and this revision's), so a
//!   caller reusing the struct in a loop needs no reset. It is not rewritten
//!   when the call returns `GF_AGAIN` or an error. It is the size of what was
//!   written, not of the caller's allocation.
//!
//! Names follow C convention (`gf_result`, `GF_OK`, ...), not Rust's --
//! that's the point of this module, so `non_camel_case_types` is silenced
//! wholesale rather than per item.
#![allow(
    non_camel_case_types,
    reason = "names follow C convention (gf_result, GF_OK, ...)"
)]

/// Result code returned by every fallible `gf_*` call.
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum gf_result {
    GF_OK = 0,
    /// Nothing is available right now (no queued event, no ready frame).
    /// Not an error -- callers poll again later.
    GF_AGAIN = 1,
    /// A null pointer, a wrong `struct_size`, or another malformed
    /// argument. Also returned when a call caught an internal panic: no
    /// panic ever crosses the library boundary.
    GF_ERR_INVALID = 2,
    /// The call is not valid for the client's current state: `connect`
    /// called twice, input or a display-mode request sent before connect
    /// or after disconnect, or the handle busy in `connect`/`disconnect`.
    GF_ERR_STATE = 3,
    /// Network, tailnet or bootstrap failure.
    GF_ERR_IO = 4,
    /// No usable GPU, or a GPU operation failed.
    GF_ERR_GPU = 5,
}

/// How to interpret [`gf_frame::planes`].
#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum gf_handle_type {
    /// Linux dmabuf: `gf_plane::fd` is a PRIME fd. The only type produced
    /// today; the others are reserved.
    GF_HANDLE_DMABUF = 0,
    GF_HANDLE_WIN32_NT = 1,
    GF_HANDLE_IOSURFACE = 2,
    GF_HANDLE_CPU = 3,
}

/// A damaged rectangle, in pixel coordinates.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct gf_rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// One plane of a [`gf_frame`]'s image data.
///
/// ## Ownership
///
/// `fd` is owned by the library. It stays open until the frame is passed
/// to `gf_client_release_frame` (also across a server-driven resize), or
/// until `gf_client_disconnect` / `gf_client_destroy`, whichever comes
/// first. The caller must NOT close it -- `dup(2)` it first if a
/// longer-lived handle is needed.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct gf_plane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
}

/// One decoded frame, ready for the host to import and present.
///
/// ## Ownership
///
/// - `planes[i].fd`: owned by the library, valid until the matching
///   `gf_client_release_frame`, or `gf_client_disconnect` /
///   `gf_client_destroy`. Do not close it; `dup(2)` for a longer life.
/// - `acquire_fence_fd`: owned by the CALLER, who must close it. Always
///   `-1` today (the frame is already signalled by the time
///   `gf_client_acquire_frame` returns it -- there is no fence to wait on).
/// - `damage`: points into library memory. Valid only until the matching
///   `gf_client_release_frame` call; do not retain the pointer past it.
///
/// ## Identity
///
/// `frame_id` is unique within a session and restarts at 0 after a
/// reconnect. `buffer_id` names a slot in the library's buffer ring, NOT a
/// stable image: after a resize the same `buffer_id` can name a different
/// dmabuf of a different size. A host that caches imported images by
/// `buffer_id` must re-import whenever `width`, `height`, `drm_modifier` or
/// the plane fds differ from what it cached.
#[repr(C)]
#[derive(Debug)]
pub struct gf_frame {
    pub struct_size: u32,
    pub frame_id: u32,
    pub buffer_id: u32,
    pub handle_type: gf_handle_type,
    pub width: u32,
    pub height: u32,
    pub drm_modifier: u64,
    /// DRM fourcc of the pixels in every plane: `DRM_FORMAT_ARGB8888`
    /// (`0x34325241`) in this revision. The alpha channel is meaningless (an
    /// opaque desktop), so import it as XRGB or ignore alpha; blending as ARGB
    /// would show whatever is behind the window.
    pub drm_format: u32,
    pub n_planes: u32,
    pub planes: [gf_plane; 4],
    pub acquire_fence_fd: i32,
    pub n_damage: u32,
    pub damage: *const gf_rect,
    /// Appended after revision 1 (a caller built against the older header never
    /// sees these four): the input-to-display latency of an echoed input, valid
    /// when `has_input_echo` is set. Set on the first frame that presents
    /// content of the `frame_seq` the server named as answering an INPUT: for an
    /// H.264 frame, the publish that shows its decoded picture. If several echoes
    /// become visible in one frame, the newest is reported.
    ///
    /// `input_latency_us` is the total, on the client's own clock (the INPUT's
    /// stamp to this frame being published); `server_latency_us` is the share
    /// the server spent (injection to its FRAME_INFO being built; queueing and
    /// pacing excluded). Network plus client is the difference. `echo_source` is
    /// 0 when the library guessed (the first changed frame after the injection:
    /// a heuristic, not proven causality) and 1 when the embedder named the frame.
    pub has_input_echo: bool,
    pub input_latency_us: u32,
    pub server_latency_us: u32,
    pub echo_source: u8,
}

/// What the client knows about its own display, so the server can negotiate a
/// mode that fits. Part of [`gf_client_config`]; `max_width == 0` or
/// `max_height == 0` means "not known" and nothing is sent.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct gf_display {
    /// Largest picture the display can show, in pixels.
    pub max_width: u16,
    pub max_height: u16,
    /// Thousandths: 1000 is 1.0x. Must be nonzero when the display is known.
    pub scale_milli: u16,
    /// Physical size in millimetres. Advisory; 0 means unknown.
    pub mm_width: u16,
    pub mm_height: u16,
}

/// Configuration for [`crate::gf_client_create`].
///
/// `struct_size` MUST be set to `sizeof(gf_client_config)` by the caller. A
/// struct from an older header (smaller, but at least the size of revision 1)
/// is accepted and its missing trailing fields read as zero; a struct from a
/// newer header is accepted if the fields this library does not know are all
/// zero. Anything else is `GF_ERR_INVALID`. Zero the whole struct (`memset`, or
/// `= {0}`) before filling it, so fields a newer header adds read as unset. A
/// `struct_size` above 4096 is refused as an uninitialised one.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct gf_client_config {
    pub struct_size: u32,
    pub hostname: *const libc::c_char,
    pub state_dir: *const libc::c_char,
    pub authkey: *const libc::c_char,
    /// A *request*, not an assertion: whether the host wants H.264 decode if
    /// this machine can do it (nonzero means yes). `gf_client_supports_h264`
    /// returns the answer -- a host that asks for H.264 on a machine without
    /// VA-API gets `false` there and a working session on the tile codecs, not
    /// a failure.
    pub supports_h264: u8,
    /// Ignored. Reserved: it once selected raw palette indices, which every
    /// client now decodes (HELLO has no capability bit for it). The field stays
    /// so the struct's layout does not change.
    pub indices_raw: u8,
    /// `0` means "use the library's default" (currently 3).
    pub n_export_buffers: u32,
    pub n_preferred_modifiers: u32,
    /// Array of `n_preferred_modifiers` `u64`s, most-preferred first. May
    /// be null when `n_preferred_modifiers == 0`.
    pub preferred_modifiers: *const u64,
    /// The tailnet control server to join (e.g. a headscale), a NUL-terminated
    /// URL. Null or empty means tsnet's default: the `TS_CONTROL_URL`
    /// environment variable as the process started with it, else the public
    /// Tailscale control plane.
    pub control_url: *const libc::c_char,
    /// The display this client shows the picture on; see [`gf_display`].
    pub display: gf_display,
}

// SAFETY: every field is an integer or a raw pointer, so every bit pattern is a
// valid value, which is what `abi::read_in` needs of a struct it fills by byte
// copy.
unsafe impl crate::abi::Pod for gf_client_config {}

/// Size of revision 1 of [`gf_client_config`], the least a caller may claim.
/// Not exported to C (`pub(crate)`).
pub(crate) const GF_CLIENT_CONFIG_SIZE_V1: usize = size_of::<gf_client_config>();
/// Size of revision 1 of [`gf_event`].
pub(crate) const GF_EVENT_SIZE_V1: usize = size_of::<gf_event>();
/// Size of revision 1 of [`gf_frame`]: where the input-latency fields, appended
/// after it, begin. Not `size_of::<gf_frame>()`: that grows with every field
/// appended, and a caller built against an older header would be refused. The
/// literal pins the layout, so moving a field of revision 1 fails to compile.
pub(crate) const GF_FRAME_SIZE_V1: usize = std::mem::offset_of!(gf_frame, has_input_echo);
const _: () = assert!(
    GF_FRAME_SIZE_V1 == 104,
    "revision 1 of gf_frame is 104 bytes"
);

#[repr(u32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum gf_event_type {
    GF_EVENT_CONNECTED = 0,
    GF_EVENT_DISCONNECTED = 1,
    GF_EVENT_RESIZED = 2,
    GF_EVENT_FRAME_READY = 3,
    GF_EVENT_ERROR = 4,
}

/// One event popped by [`crate::gf_client_next_event`].
///
/// `struct_size` MUST be set to `sizeof(gf_event)` by the caller before the
/// call, and is rewritten with the number of bytes the library wrote (not when
/// the call returns `GF_AGAIN` or an error). It is the size of what was
/// written, not of the caller's allocation. A struct from a newer header is
/// accepted and only the part this revision knows is written. At most 4096.
///
/// ## The queue is bounded and lossy
///
/// Events are not a log. A host that is slow sees fewer events than the library
/// produced:
///
/// - `GF_EVENT_FRAME_READY` **coalesces**. At most one is queued: a new one
///   replaces the one still waiting and goes to the back of the queue, behind
///   anything queued since. Its `frame_id` is the newest published frame, and
///   `gf_client_acquire_frame` returns the latest frame whatever id the event
///   carries, so FRAME_READY events are not a frame counter: several frames
///   published, one event seen.
/// - A directly repeated identical `GF_EVENT_ERROR` is collapsed into one.
/// - The queue holds at most 1024 events. Past that the oldest event that is not
///   `GF_EVENT_DISCONNECTED` is dropped, so a host that stops draining can lose
///   a `GF_EVENT_RESIZED` or `GF_EVENT_CONNECTED` too; read the size from the
///   frame (`gf_frame::width`/`height`), not only from RESIZED.
#[repr(C)]
#[derive(Debug)]
pub struct gf_event {
    pub struct_size: u32,
    pub kind: gf_event_type,
    /// Valid for `GF_EVENT_RESIZED`.
    pub width: u32,
    /// Valid for `GF_EVENT_RESIZED`.
    pub height: u32,
    /// Valid for `GF_EVENT_FRAME_READY`.
    pub frame_id: u32,
    /// Valid for `GF_EVENT_DISCONNECTED` and `GF_EVENT_ERROR`. NUL-terminated
    /// UTF-8, truncated to 255 bytes + NUL (never mid-character) if the
    /// underlying message is longer. Control characters are replaced by
    /// `?`: the text can originate on the network.
    /// A fixed inline buffer rather than an owned pointer deliberately: a
    /// `const char *` here would need its own ownership rule and free
    /// function for what is only ever a short diagnostic string.
    pub message: [libc::c_char; 256],
    /// Valid for `GF_EVENT_DISCONNECTED`. `true` when the server ended this
    /// session deliberately (eviction by another client) -- an ordinary
    /// hand-off, safe for a host to treat as a clean exit. `false` for a
    /// transport failure (idle timeout, reset, TLS failure, ...), which is
    /// not.
    pub disconnect_expected: bool,
}
