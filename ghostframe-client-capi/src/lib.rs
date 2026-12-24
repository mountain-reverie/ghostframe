// SPDX-License-Identifier: MIT OR Apache-2.0
//! C ABI shim over `ghostframe-client-native`.
//!
//! This crate holds NO logic of its own: every `gf_*` function validates
//! its arguments, converts to/from the Rust types in [`ghostframe_client_native`],
//! and returns. The exceptions are the small amount of bookkeeping needed to
//! keep a `gf_frame`'s `damage` pointer valid between
//! `gf_client_acquire_frame` and `gf_client_release_frame`, and the lock that
//! makes the threading contract on [`gf_client`] true.
//!
//! ## No panic may cross the FFI boundary
//!
//! Unwinding out of an `extern "C" fn` into C code is undefined behaviour.
//! Every function whose body can panic (a `.unwrap()` deep in a dependency,
//! an allocation failure, ...) is wrapped in [`std::panic::catch_unwind`];
//! a caught panic is reported as [`gf_result::GF_ERR_INVALID`] (or, for
//! functions that don't return a `gf_result`, treated as a no-op/error
//! sentinel appropriate to that function).
//!
//! ## `struct_size`
//!
//! [`gf_client_config`], [`gf_event`] and [`gf_frame`] all start with a
//! `struct_size` field the caller sets to `sizeof(...)` of the type it was
//! built against. Any size from revision 1's up to a sanity bound is accepted,
//! so a program built against a NEWER header keeps working with an older
//! library, and one built against an older header with a newer library; the
//! library works on the part both know. The rules, and why they cannot read or
//! write past what the caller promised, are in `abi`. A size below revision
//! 1's, a null or misaligned pointer, or (for an input) a nonzero field this
//! library does not know, is `GF_ERR_INVALID`.
//!
//! ## ABI revision
//!
//! [`GF_ABI_VERSION`] counts incompatible revisions of this surface; it is 1
//! now and only a break of the rules above would raise it. `gf_abi_version()`
//! returns the revision of the library actually loaded, which a host built
//! against a header can compare with the macro. `GF_VERSION_MAJOR/MINOR/PATCH`
//! in the header are the crate's version, for display.

#![allow(
    non_camel_case_types,
    reason = "`gf_client` follows C naming, not Rust's"
)]

pub(crate) mod abi;
pub mod types;

pub use types::*;

use ghostframe_client_native::{Client, ClientError, ClientEvent, Config};
use std::collections::HashMap;
use std::ffi::CStr;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Mutex, RwLock, RwLockReadGuard, TryLockError};

/// The revision of this C ABI: struct layouts, enum widths and the
/// `struct_size` rules. The one deliberately exported constant (cbindgen writes
/// it into the header as a `#define`), so a host can build against it and ask
/// the library it loaded for [`gf_abi_version`].
pub const GF_ABI_VERSION: u32 = 1;

/// Most export buffers a host may ask for. Each is a GPU allocation; an
/// unchecked `u32` here is a remote-sized allocation loop.
const MAX_EXPORT_BUFFERS: u32 = 16;
/// Most preferred DRM modifiers a host may list. Real drivers report a few
/// dozen at most.
const MAX_PREFERRED_MODIFIERS: u32 = 256;

/// An embedded ghostframe session.
///
/// ## Threading contract
///
/// - Every `gf_client_*` function may be called from any thread, including
///   concurrently with any other, EXCEPT `gf_client_destroy`.
/// - `gf_client_destroy` must be the last call: no other call on the same
///   handle may be running or start afterwards. The library cannot enforce
///   this; calling it concurrently is undefined behaviour.
/// - `gf_client_connect` and `gf_client_disconnect` take the handle
///   exclusively for their duration (`connect` blocks for seconds; they
///   wait for each other rather than cancelling). While one runs, other
///   threads' calls do not block: `gf_client_acquire_frame` returns
///   `GF_AGAIN`, `gf_client_push_*` and `gf_client_request_display_mode`
///   return `GF_ERR_STATE`, and `gf_client_release_frame` has no effect
///   (retry it afterwards). `gf_client_next_event`, `gf_client_event_fd`
///   and `gf_client_supports_h264` always work, so the event fd can be put
///   in a poll set before `connect`.
/// - Events are not tied to a thread: `gf_client_next_event` may be called
///   from any thread, and each event is delivered to exactly one caller.
///
/// Frames do not survive `gf_client_disconnect`: every `gf_frame` acquired
/// before it, with its fds and `damage` pointer, is invalid afterwards (do
/// not release it), and frame ids restart on the next `gf_client_connect`.
/// Like `gf_client_destroy`, disconnect must be externally synchronised
/// against any thread still using an acquired frame (importing its fds or
/// reading `damage`).
pub struct gf_client {
    // Read-locked (with `try_read`, never blocking) by every call;
    // write-locked only by connect/disconnect. This is what makes the
    // contract above sound: no `&mut Client` ever coexists with a `&Client`.
    inner: RwLock<Client>,
    // Cached at create time so they stay answerable while connect holds the
    // write lock: both are fixed for the `Client`'s life.
    event_fd: i32,
    supports_h264: bool,
    // The event queue has its own lock, so events stay readable (and the
    // level-triggered event fd stays drainable) while connect holds the
    // write lock.
    events: std::sync::Arc<ghostframe_client_native::event::EventQueue>,
    // Not part of the public contract: per-`frame_id` stash of the converted
    // damage list, so `gf_frame::damage` has somewhere stable to point until
    // `gf_client_release_frame`. `Client::acquire_frame` hands back an owned
    // `Vec` that would otherwise be dropped when the call returns.
    damage: Mutex<HashMap<u32, Vec<gf_rect>>>,
}

// A `gf_client` is shared across threads by contract.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<gf_client>();
};

impl gf_client {
    /// Shared access, or `None` while connect/disconnect holds the handle.
    fn read(&self) -> Option<RwLockReadGuard<'_, Client>> {
        match self.inner.try_read() {
            Ok(g) => Some(g),
            Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }
}

/// Run `f`, catching any panic and mapping it to `err`. Every `extern "C"
/// fn` body goes through this (or [`guard_void`]) -- see the module doc.
fn guard<F: FnOnce() -> gf_result>(err: gf_result, f: F) -> gf_result {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(err)
}

/// Like [`guard`], for functions with no return value.
fn guard_void<F: FnOnce()>(f: F) {
    let _ = catch_unwind(AssertUnwindSafe(f));
}

fn map_client_error(e: &ClientError) -> gf_result {
    match e {
        ClientError::Gpu(_) => gf_result::GF_ERR_GPU,
        ClientError::Connect(_) => gf_result::GF_ERR_STATE,
        // `DebugMap` and `Cdf53Coverage` are test/diagnostic-only
        // (`Client::debug_map_frame` / `Client::cdf53_coverage` are not
        // exposed through this C ABI at all), but the match must stay
        // exhaustive -- grouped with the other I/O-flavored failures rather
        // than given its own `gf_result` variant nothing would ever produce
        // through this surface.
        ClientError::Bridge(_)
        | ClientError::Io(_)
        | ClientError::Bootstrap(_)
        | ClientError::Net(_)
        | ClientError::DebugMap(_)
        | ClientError::Cdf53Coverage(_) => gf_result::GF_ERR_IO,
    }
}

/// Write `msg` into a fixed `gf_event` message buffer: control characters
/// (including ESC, so a network-supplied string cannot drive the host's
/// terminal) become `?`, the result is truncated to 255 bytes on a UTF-8
/// character boundary, NUL-terminated, and the tail zeroed.
///
/// Writes through a raw pointer: `dst` points into caller-owned memory that
/// may be uninitialised, and a reference to it would be unsound.
///
/// # Safety
/// `dst` must be valid for writing 256 bytes.
unsafe fn fill_message(dst: *mut [libc::c_char; 256], msg: &str) {
    let mut buf = [0u8; 256];
    let mut n = 0usize;
    for ch in msg.chars() {
        let ch = if ch.is_control() { '?' } else { ch };
        let len = ch.len_utf8();
        if n + len > 255 {
            break;
        }
        ch.encode_utf8(&mut buf[n..n + len]);
        n += len;
    }
    // `.cast()` rather than `as`: `c_char` is `i8` on x86-64 but `u8` on
    // aarch64, so an `as` cast is real on one and a no-op on the other, and
    // `clippy::unnecessary_cast` fires on the no-op (ARM only; CI is x86).
    // SAFETY: caller guarantees 256 writable bytes; `u8` and `c_char` have
    // the same size and alignment.
    unsafe { dst.cast::<[u8; 256]>().write(buf) };
}

/// Create a client. Does not touch the network or the GPU; see
/// `gf_client_connect`.
///
/// `cfg->struct_size` must be `sizeof(gf_client_config)` (or, from an older
/// header, no less than revision 1's). `*out` is written
/// only on `GF_OK`. `n_export_buffers` above 16 and `n_preferred_modifiers`
/// above 256 are rejected with `GF_ERR_INVALID`.
///
/// # Safety
/// `cfg` must be null or point to a valid, readable `gf_client_config`.
/// `out` must be null or point to a valid, writable `*mut gf_client`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_create(
    cfg: *const gf_client_config,
    out: *mut *mut gf_client,
) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if cfg.is_null() || out.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: the caller's contract is a readable `gf_client_config` of
        // the size its `struct_size` says; `read_in` checks the pointer and
        // the size before reading and copies the common prefix.
        let cfg = match unsafe { abi::read_in(cfg, GF_CLIENT_CONFIG_SIZE_V1) } {
            Ok(cfg) => cfg,
            Err(e) => return e,
        };

        // SAFETY: the pointers inside `cfg` are the caller's, under the
        // contract documented on this function.
        let config = match unsafe { config_from_c(&cfg) } {
            Ok(c) => c,
            Err(e) => return e,
        };

        let client = match Client::new(config) {
            Ok(c) => c,
            Err(e) => return map_client_error(&e),
        };

        let handle = Box::new(gf_client {
            event_fd: client.event_fd(),
            supports_h264: client.supports_h264(),
            events: client.event_queue(),
            inner: RwLock::new(client),
            damage: Mutex::new(HashMap::new()),
        });
        // SAFETY: `out` is non-null per the check above.
        unsafe {
            *out = Box::into_raw(handle);
        }
        gf_result::GF_OK
    })
}

/// Destroy a client: disconnects if connected, closes every fd handed out
/// in a `gf_frame`, frees the handle. Must be the last call on the handle;
/// see the threading contract on `gf_client`.
///
/// # Safety
/// `c` must be null or a pointer previously returned by
/// [`gf_client_create`] and not yet passed to `gf_client_destroy`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_destroy(c: *mut gf_client) {
    guard_void(move || {
        if c.is_null() {
            return;
        }
        // SAFETY: non-null, and per this function's contract, a live
        // handle not yet destroyed and used by no other thread --
        // reclaiming it here is exactly what "destroy" means; `Client`'s
        // `Drop` tears down its threads.
        drop(unsafe { Box::from_raw(c) });
    });
}

/// The eventfd to add to the host's `poll`/`epoll` set; readable whenever
/// `gf_client_next_event` has something to return. Valid for the life of the
/// handle, including before `connect`. Returns -1 for a null client.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_event_fd(c: *const gf_client) -> i32 {
    catch_unwind(AssertUnwindSafe(move || {
        if c.is_null() {
            return -1;
        }
        // SAFETY: non-null per the check above; validity is the caller's
        // contract.
        unsafe { &*c }.event_fd
    }))
    .unwrap_or(-1)
}

/// The H.264 capability the client actually advertised.
///
/// `gf_client_config.supports_h264` is a *request*; this is the *answer*. A
/// host that asked for H.264 on a machine without VA-API gets `false` here
/// and a working session on the tile codecs.
///
/// Returns `false` for a null client.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_supports_h264(c: *const gf_client) -> bool {
    catch_unwind(AssertUnwindSafe(move || {
        if c.is_null() {
            return false;
        }
        // SAFETY: non-null per the check above; validity is the caller's
        // contract.
        unsafe { &*c }.supports_h264
    }))
    .unwrap_or(false)
}

/// Pop the oldest queued event. Never blocks, even during connect.
/// Returns `GF_AGAIN` when the queue is empty.
///
/// `out->struct_size` must be `sizeof(gf_event)`. `out` is written only on
/// `GF_OK`; all of its fields are then initialised.
///
/// # Safety
/// `c` and `out` must each be null or point to valid memory as documented
/// on their types.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_next_event(
    c: *const gf_client,
    out: *mut gf_event,
) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() || out.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: the caller's contract is `size_of` bytes of writable memory
        // behind `out`, as its `struct_size` says; `claimed_out_size` checks
        // the pointer and the size before anything is written.
        let claimed = match unsafe { abi::claimed_out_size(out, GF_EVENT_SIZE_V1) } {
            Ok(n) => n,
            Err(e) => return e,
        };
        // SAFETY: non-null per the checks above; validity is the caller's.
        let handle = unsafe { &*c };
        let Some(ev) = handle.events.pop() else {
            return gf_result::GF_AGAIN;
        };

        // Built in a zeroed local and copied out as a whole (up to the size
        // the caller promised): the caller's memory may be uninitialised, and
        // a local never leaks a padding byte of this stack into it.
        let mut local = std::mem::MaybeUninit::<gf_event>::zeroed();
        let o = local.as_mut_ptr();
        let (kind, width, height, frame_id, expected, message): (_, u32, u32, u32, bool, &str) =
            match &ev {
                ClientEvent::Connected => (gf_event_type::GF_EVENT_CONNECTED, 0, 0, 0, false, ""),
                ClientEvent::Disconnected { reason, expected } => (
                    gf_event_type::GF_EVENT_DISCONNECTED,
                    0,
                    0,
                    0,
                    *expected,
                    reason.as_str(),
                ),
                ClientEvent::Resized { width, height } => (
                    gf_event_type::GF_EVENT_RESIZED,
                    *width,
                    *height,
                    0,
                    false,
                    "",
                ),
                ClientEvent::FrameReady { frame_id } => (
                    gf_event_type::GF_EVENT_FRAME_READY,
                    0,
                    0,
                    *frame_id,
                    false,
                    "",
                ),
                ClientEvent::Error { message } => (
                    gf_event_type::GF_EVENT_ERROR,
                    0,
                    0,
                    0,
                    false,
                    message.as_str(),
                ),
            };
        // SAFETY: `o` points at the zeroed local; `out` was validated above for
        // `claimed` bytes.
        unsafe {
            std::ptr::addr_of_mut!((*o).kind).write(kind);
            std::ptr::addr_of_mut!((*o).width).write(width);
            std::ptr::addr_of_mut!((*o).height).write(height);
            std::ptr::addr_of_mut!((*o).frame_id).write(frame_id);
            std::ptr::addr_of_mut!((*o).disconnect_expected).write(expected);
            fill_message(std::ptr::addr_of_mut!((*o).message), message);
            abi::write_out(out, claimed, &mut local);
        }
        gf_result::GF_OK
    })
}

/// Bring the session up: join the tailnet, open the transport, start the
/// library's threads. BLOCKS for seconds. Takes the handle exclusively for
/// its duration (see the threading contract on `gf_client`).
///
/// `host` must be NUL-terminated UTF-8. Returns `GF_ERR_STATE` if already
/// connected, `GF_ERR_GPU` if no usable GPU, `GF_ERR_IO` for network and
/// bootstrap failures.
///
/// # Safety
/// `c` and `host` must each be null or point to valid memory as documented
/// on their types; `host` must be NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_connect(
    c: *mut gf_client,
    host: *const libc::c_char,
    port: u16,
) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() || host.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: `host` is non-null (checked above); the caller promises a
        // NUL-terminated string valid for the call.
        let Some(host) = (unsafe { cstr_to_string(host) }) else {
            return gf_result::GF_ERR_INVALID;
        };
        // SAFETY: non-null; a shared reference, as every call but destroy
        // forms. Exclusivity over the `Client` comes from the write lock.
        let handle = unsafe { &*c };
        let mut client = handle.inner.write().unwrap_or_else(|e| e.into_inner());
        match client.connect(&host, port) {
            Ok(()) => gf_result::GF_OK,
            Err(e) => map_client_error(&e),
        }
    })
}

/// Tear the session down: stop the library's threads and close the
/// tailnet session. Idempotent. Takes the handle exclusively for its
/// duration.
///
/// Invalidates every frame acquired before it: their fds are closed and
/// their `damage` pointers freed. Do not use or release them afterwards.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_disconnect(c: *mut gf_client) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: as in `gf_client_connect`.
        let handle = unsafe { &*c };
        let mut client = handle.inner.write().unwrap_or_else(|e| e.into_inner());
        let r = match client.disconnect() {
            Ok(()) => gf_result::GF_OK,
            Err(e) => map_client_error(&e),
        };
        // The frames died with the session; their ids restart on reconnect,
        // so a stale entry here would collide with a new frame's.
        handle
            .damage
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        r
    })
}

/// Take the newest ready frame. Never blocks. Returns `GF_AGAIN` when no
/// frame is ready (or while connect/disconnect is running).
///
/// `out->struct_size` must be `sizeof(gf_frame)`. `out` is written only on
/// `GF_OK`. Every frame returned must be passed to
/// `gf_client_release_frame` exactly once (unless `gf_client_disconnect`
/// intervenes: see the threading contract on `gf_client`).
///
/// # Safety
/// `c` and `out` must each be null or point to valid memory as documented
/// on their types.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_acquire_frame(
    c: *const gf_client,
    out: *mut gf_frame,
) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() || out.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: as in `gf_client_next_event`.
        let claimed = match unsafe { abi::claimed_out_size(out, GF_FRAME_SIZE_V1) } {
            Ok(n) => n,
            Err(e) => return e,
        };
        // SAFETY: non-null; validity is the caller's contract.
        let handle = unsafe { &*c };
        let Some(guard) = handle.read() else {
            return gf_result::GF_AGAIN;
        };
        let Some(pf) = guard.acquire_frame() else {
            return gf_result::GF_AGAIN;
        };

        emit_frame(handle, &guard, pf, out, claimed)
    })
}

/// Convert an acquired frame into the caller's `gf_frame` (up to the `claimed`
/// bytes it promised), stashing its damage list in `handle` until release.
/// Split out of [`gf_client_acquire_frame`] so a test can hand it a frame the
/// render thread did not make.
fn emit_frame(
    handle: &gf_client,
    guard: &Client,
    pf: ghostframe_client_native::PublishedFrame,
    out: *mut gf_frame,
    claimed: usize,
) -> gf_result {
    let mut planes = [gf_plane {
        fd: -1,
        offset: 0,
        stride: 0,
    }; 4];
    let n_planes = pf.planes.len().min(4);
    for (slot, p) in planes.iter_mut().zip(pf.planes.iter()).take(n_planes) {
        let (Ok(offset), Ok(stride)) = (u32::try_from(p.offset), u32::try_from(p.stride)) else {
            // Does not fit the ABI; hand the buffer straight back.
            guard.release_frame(pf.frame_id);
            return gf_result::GF_ERR_GPU;
        };
        *slot = gf_plane {
            fd: pf.fd,
            offset,
            stride,
        };
    }

    let damage: Vec<gf_rect> = pf
        .damage
        .iter()
        .map(|r| gf_rect {
            x: r.x,
            y: r.y,
            w: r.w,
            h: r.h,
        })
        .collect();
    let n_damage = damage.len() as u32;

    // Stash the converted damage in the handle so its allocation
    // outlives this call, then take the pointer from the stashed copy
    // (not the pre-insert `Vec`) -- the pointer must point at whatever
    // memory actually survives past this function returning. Frame ids
    // are unique for the life of a session, so this never replaces (and
    // frees) the list of a frame the host still holds.
    let damage_ptr = {
        let mut store = handle.damage.lock().unwrap_or_else(|e| e.into_inner());
        store.insert(pf.frame_id, damage);
        let stored = store.get(&pf.frame_id).expect("just inserted");
        if stored.is_empty() {
            std::ptr::null()
        } else {
            stored.as_ptr()
        }
    };

    // Built in a zeroed local and copied out up to the size the caller
    // promised, as in `gf_client_next_event`.
    let mut local = std::mem::MaybeUninit::<gf_frame>::zeroed();
    let o = local.as_mut_ptr();
    // SAFETY: `o` points at the zeroed local; `out` was validated above for
    // `claimed` bytes.
    unsafe {
        std::ptr::addr_of_mut!((*o).frame_id).write(pf.frame_id);
        std::ptr::addr_of_mut!((*o).buffer_id).write(pf.buffer_id);
        std::ptr::addr_of_mut!((*o).handle_type).write(gf_handle_type::GF_HANDLE_DMABUF);
        std::ptr::addr_of_mut!((*o).width).write(pf.width);
        std::ptr::addr_of_mut!((*o).height).write(pf.height);
        std::ptr::addr_of_mut!((*o).drm_modifier).write(pf.modifier);
        std::ptr::addr_of_mut!((*o).drm_format).write(pf.drm_format);
        std::ptr::addr_of_mut!((*o).n_planes).write(n_planes as u32);
        std::ptr::addr_of_mut!((*o).planes).write(planes);
        std::ptr::addr_of_mut!((*o).acquire_fence_fd).write(-1);
        std::ptr::addr_of_mut!((*o).n_damage).write(n_damage);
        std::ptr::addr_of_mut!((*o).damage).write(damage_ptr);
        if let Some(l) = pf.input_latency {
            std::ptr::addr_of_mut!((*o).has_input_echo).write(true);
            std::ptr::addr_of_mut!((*o).input_latency_us).write(l.total_us);
            std::ptr::addr_of_mut!((*o).server_latency_us).write(l.server_us);
            std::ptr::addr_of_mut!((*o).echo_source).write(l.echo_source);
        }
        abi::write_out(out, claimed, &mut local);
    }

    gf_result::GF_OK
}

/// Return a frame to the library. Releasing a `frame_id` that was not
/// acquired, or was already released, does nothing.
///
/// After this call the frame's fds may be closed (immediately, if the
/// session was resized since it was acquired) and its `damage` pointer is
/// freed.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_release_frame(c: *const gf_client, frame_id: u32) {
    guard_void(move || {
        if c.is_null() {
            return;
        }
        // SAFETY: non-null; validity is the caller's contract.
        let handle = unsafe { &*c };
        // Only a frame this shim handed out is forwarded. An id that was
        // never acquired may still be sitting unacquired in the library's
        // slot, and releasing its buffer would free a dmabuf that
        // `gf_client_acquire_frame` can still hand out.
        let mut store = handle.damage.lock().unwrap_or_else(|e| e.into_inner());
        let Some(damage) = store.remove(&frame_id) else {
            return;
        };
        drop(store);
        match handle.read() {
            Some(guard) => guard.release_frame(frame_id),
            // connect/disconnect is running. Keep the frame acquirable-for-
            // release so the caller can retry; dropping it here would leak
            // the buffer for the rest of the session.
            None => {
                handle
                    .damage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(frame_id, damage);
            }
        }
    });
}

/// Report that a frame the host showed reached the screen at
/// `presented_ns`, a `CLOCK_MONOTONIC` time in nanoseconds, on an output that
/// refreshes every `refresh_ns` nanoseconds.
///
/// This is what Wayland's `wp_presentation_feedback.presented` event carries
/// when the compositor's `wp_presentation.clock_id` is `CLOCK_MONOTONIC`
/// (convert other clocks first), or a compositor's own vblank time. From the
/// first report on, the library publishes at most once per refresh, half a
/// refresh before each predicted presentation, rather than as soon as the
/// first update after a quiet spell arrives: an update that comes as a burst
/// of datagrams then lands in one picture. Report every presented frame if
/// you can; one report is enough to start, and the library keeps the phase
/// while nothing is presented.
///
/// Callable before `gf_client_connect`; the timing carries over to later
/// sessions. Returns `GF_ERR_INVALID` (and changes nothing) for a refresh
/// outside 2 to 200 ms -- `0`, the protocol's "unknown", included -- or a time
/// more than a second ahead of the clock, and `GF_ERR_STATE` while
/// `gf_client_connect` or `gf_client_disconnect` is running.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_presentation_feedback(
    c: *const gf_client,
    presented_ns: u64,
    refresh_ns: u32,
) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: non-null; validity is the caller's contract.
        let handle = unsafe { &*c };
        match handle.read() {
            Some(g) if g.presentation_feedback(presented_ns, refresh_ns) => gf_result::GF_OK,
            Some(_) => gf_result::GF_ERR_INVALID,
            None => gf_result::GF_ERR_STATE,
        }
    })
}

/// Run `f` against the shared client, mapping "handle busy" and "not
/// connected" to `GF_ERR_STATE`.
fn with_connected_client(c: *const gf_client, f: impl FnOnce(&Client)) -> gf_result {
    guard(gf_result::GF_ERR_INVALID, move || {
        if c.is_null() {
            return gf_result::GF_ERR_INVALID;
        }
        // SAFETY: non-null; validity is the caller's contract on the
        // calling `extern "C"` function.
        let handle = unsafe { &*c };
        match handle.read() {
            Some(g) if g.is_connected() => {
                f(&g);
                gf_result::GF_OK
            }
            _ => gf_result::GF_ERR_STATE,
        }
    })
}

/// Ask the server to switch to `width` x `height`. Fire and forget: the
/// outcome arrives as `GF_EVENT_RESIZED`. Call it on every window resize;
/// the server debounces. `GF_ERR_STATE` before connect or after disconnect.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_request_display_mode(
    c: *const gf_client,
    width: u16,
    height: u16,
) -> gf_result {
    with_connected_client(c, |cl| cl.request_display_mode(width, height))
}

/// Send a pointer motion. `GF_ERR_STATE` before connect or after disconnect.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_push_pointer_motion(
    c: *const gf_client,
    x: i16,
    y: i16,
) -> gf_result {
    with_connected_client(c, |cl| cl.push_pointer_motion(x, y))
}

/// Send a pointer button press (`down` nonzero) or release. `GF_ERR_STATE`
/// before connect or after disconnect.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_push_pointer_button(
    c: *const gf_client,
    x: i16,
    y: i16,
    button: u8,
    down: u8,
) -> gf_result {
    with_connected_client(c, |cl| cl.push_pointer_button(x, y, button, down != 0))
}

/// Send a wheel scroll. `GF_ERR_STATE` before connect or after disconnect.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_push_wheel(c: *const gf_client, dx: i16, dy: i16) -> gf_result {
    with_connected_client(c, |cl| cl.push_wheel(dx, dy))
}

/// Send a key press (`down` nonzero) or release (X11 keysym). `GF_ERR_STATE`
/// before connect or after disconnect.
///
/// # Safety
/// `c` must be null or a valid, live `gf_client` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_client_push_key(
    c: *const gf_client,
    keysym: u32,
    down: u8,
) -> gf_result {
    with_connected_client(c, |cl| cl.push_key(keysym, down != 0))
}

/// Library version. Any pointer may be null.
///
/// # Safety
/// `major`, `minor` and `patch` must each be null or a valid, writable
/// `u32` pointer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_version(major: *mut u32, minor: *mut u32, patch: *mut u32) {
    guard_void(move || {
        let parts: Vec<u32> = env!("CARGO_PKG_VERSION")
            .split('.')
            .map(|p| p.parse().unwrap_or(0))
            .collect();
        let (maj, min, pat) = (
            parts.first().copied().unwrap_or(0),
            parts.get(1).copied().unwrap_or(0),
            parts.get(2).copied().unwrap_or(0),
        );
        if !major.is_null() {
            // SAFETY: non-null per the check above; the caller promised a
            // valid, writable `u32` (the `# Safety` section).
            unsafe { *major = maj };
        }
        if !minor.is_null() {
            // SAFETY: non-null per the check above; the caller promised a
            // valid, writable `u32` (the `# Safety` section).
            unsafe { *minor = min };
        }
        if !patch.is_null() {
            // SAFETY: non-null per the check above; the caller promised a
            // valid, writable `u32` (the `# Safety` section).
            unsafe { *patch = pat };
        }
    });
}

/// The revision of the C ABI of the library actually loaded: compare with
/// `GF_ABI_VERSION` from the header the host was built against. A different
/// number means the layouts or rules this header describes do not hold.
#[unsafe(no_mangle)]
pub extern "C" fn gf_abi_version() -> u32 {
    GF_ABI_VERSION
}

/// A static, NUL-terminated name for a `gf_result` value, e.g. `"GF_OK"`.
/// Takes the raw integer so a value that is not a valid `gf_result` (from a
/// newer library, or corrupt) yields `"GF_ERR_UNKNOWN"` instead of
/// undefined behaviour. Never returns null; the string is never freed.
///
/// # Safety
/// Callable with any value; `unsafe` only for consistency with the rest of
/// the `extern "C"` surface.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn gf_result_str(r: u32) -> *const libc::c_char {
    let s: &[u8] = match r {
        x if x == gf_result::GF_OK as u32 => b"GF_OK\0",
        x if x == gf_result::GF_AGAIN as u32 => b"GF_AGAIN\0",
        x if x == gf_result::GF_ERR_INVALID as u32 => b"GF_ERR_INVALID\0",
        x if x == gf_result::GF_ERR_STATE as u32 => b"GF_ERR_STATE\0",
        x if x == gf_result::GF_ERR_IO as u32 => b"GF_ERR_IO\0",
        x if x == gf_result::GF_ERR_GPU as u32 => b"GF_ERR_GPU\0",
        _ => b"GF_ERR_UNKNOWN\0",
    };
    s.as_ptr().cast()
}

/// The native client's [`Config`] for a validated-by-copy C config: every
/// pointer decoded, every size and count checked. Split from `gf_client_create`
/// so a test can read back what each C field became.
///
/// # Safety
/// Every pointer in `cfg` must be null or valid as `gf_client_create` documents:
/// the strings NUL-terminated, `preferred_modifiers` readable for
/// `n_preferred_modifiers` `u64`s.
unsafe fn config_from_c(cfg: &gf_client_config) -> Result<Config, gf_result> {
    // SAFETY: every C string field of `cfg` is null or NUL-terminated (this
    // function's `# Safety`), and `cstr_to_string` accepts null.
    let cstr = |p: *const libc::c_char| unsafe { cstr_to_string(p) };
    let hostname = match cstr(cfg.hostname) {
        Some(s) => s,
        None => return Err(gf_result::GF_ERR_INVALID),
    };
    let state_dir = match cstr(cfg.state_dir) {
        Some(s) => s,
        None => return Err(gf_result::GF_ERR_INVALID),
    };
    let authkey = match cstr(cfg.authkey) {
        Some(s) => s,
        None => return Err(gf_result::GF_ERR_INVALID),
    };
    // Null or empty: tsnet's own default. Anything else must be UTF-8.
    let control_url = if cfg.control_url.is_null() {
        None
    } else {
        match cstr(cfg.control_url) {
            Some(s) if s.is_empty() => None,
            Some(s) => Some(s),
            None => return Err(gf_result::GF_ERR_INVALID),
        }
    };
    let display = display_from_c(&cfg.display)?;

    if cfg.n_export_buffers > MAX_EXPORT_BUFFERS
        || cfg.n_preferred_modifiers > MAX_PREFERRED_MODIFIERS
    {
        return Err(gf_result::GF_ERR_INVALID);
    }
    let preferred_modifiers = if cfg.n_preferred_modifiers == 0 {
        Vec::new()
    } else if cfg.preferred_modifiers.is_null()
        || !(cfg.preferred_modifiers as usize).is_multiple_of(align_of::<u64>())
    {
        return Err(gf_result::GF_ERR_INVALID);
    } else {
        // SAFETY: non-null and aligned per the check above, count is
        // capped; the caller's contract is that `preferred_modifiers`
        // points to at least `n_preferred_modifiers` readable `u64`s.
        unsafe {
            std::slice::from_raw_parts(cfg.preferred_modifiers, cfg.n_preferred_modifiers as usize)
        }
        .to_vec()
    };

    Ok(Config {
        hostname,
        authkey,
        state_dir: state_dir.into(),
        supports_h264: cfg.supports_h264 != 0,
        n_export_buffers: cfg.n_export_buffers,
        preferred_modifiers,
        // The C ABI never exposes debug_map_frame, so a C consumer has
        // no use for CPU-mappable exports -- and paying for them would
        // pin every buffer to a small BAR aperture.
        debug_map_frames: false,
        display,
        control_url,
        // The diagnostic knobs work for a C embedder, but a library
        // linked into an arbitrary host never writes files to a path the
        // environment names: no dumps.
        gpu: ghostframe_client_native::GpuOptions::for_embedded_library_from_env(),
    })
}

/// The display of a config: `max_width` or `max_height` of 0 means none was
/// given. A given display needs a nonzero scale (the server stores it unchecked
/// and divides by it).
fn display_from_c(
    d: &gf_display,
) -> Result<Option<ghostframe_client_native::ClientDisplay>, gf_result> {
    if d.max_width == 0 || d.max_height == 0 {
        return Ok(None);
    }
    if d.scale_milli == 0 {
        return Err(gf_result::GF_ERR_INVALID);
    }
    Ok(Some(ghostframe_client_native::ClientDisplay {
        max_width: d.max_width,
        max_height: d.max_height,
        scale_milli: d.scale_milli,
        mm_width: d.mm_width,
        mm_height: d.mm_height,
    }))
}

/// # Safety
/// `p` must be null or point to a valid, NUL-terminated C string.
unsafe fn cstr_to_string(p: *const libc::c_char) -> Option<String> {
    if p.is_null() {
        return None;
    }
    // SAFETY: non-null per the check above; validity is the caller's
    // contract, documented on every function that calls this helper.
    unsafe { CStr::from_ptr(p) }
        .to_str()
        .ok()
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message_of(msg: &str) -> [u8; 256] {
        let mut dst = [0x55 as libc::c_char; 256];
        // SAFETY: `dst` is a live 256-byte array, valid for 256 bytes of writes.
        unsafe { fill_message(&mut dst, msg) };
        dst.map(|b| b.to_ne_bytes()[0])
    }

    #[test]
    fn control_bytes_are_neutralised() {
        let m = message_of("a\x1b[31mred\x07\nb\x7f");
        let end = m.iter().position(|&b| b == 0).unwrap();
        let s = std::str::from_utf8(&m[..end]).unwrap();
        assert_eq!(s, "a?[31mred??b?");
        assert!(m[end..].iter().all(|&b| b == 0), "tail not zeroed");
    }

    #[test]
    fn truncation_never_splits_a_character() {
        // 254 ASCII bytes then a 3-byte char: only the ASCII fits.
        let msg = format!("{}\u{20ac}", "x".repeat(254));
        let m = message_of(&msg);
        let end = m.iter().position(|&b| b == 0).unwrap();
        assert_eq!(end, 254);
        std::str::from_utf8(&m[..end]).expect("valid utf8");
        // And a long message stops at 255 bytes + NUL.
        let m = message_of(&"y".repeat(1000));
        assert_eq!(m.iter().position(|&b| b == 0), Some(255));
    }

    #[test]
    fn error_mapping_table() {
        use ghostframe_client_native::ClientError as E;
        assert_eq!(
            map_client_error(&E::Connect("x".into())),
            gf_result::GF_ERR_STATE
        );
        assert_eq!(
            map_client_error(&E::Bootstrap("x".into())),
            gf_result::GF_ERR_IO
        );
        assert_eq!(
            map_client_error(&E::Io(std::io::Error::other("x"))),
            gf_result::GF_ERR_IO
        );
    }

    /// A config the library accepts, with every pointer valid for the test.
    fn config(host: &CStr, dir: &CStr, key: &CStr) -> gf_client_config {
        // SAFETY: every field is an integer or a pointer; zero is valid.
        let mut cfg: gf_client_config = unsafe { std::mem::zeroed() };
        cfg.struct_size = GF_CLIENT_CONFIG_SIZE_V1 as u32;
        cfg.hostname = host.as_ptr();
        cfg.state_dir = dir.as_ptr();
        cfg.authkey = key.as_ptr();
        cfg
    }

    fn created(cfg: &gf_client_config) -> (gf_result, *mut gf_client) {
        let mut out: *mut gf_client = std::ptr::null_mut();
        // SAFETY: `cfg` is a live config of the size it claims.
        let r = unsafe { gf_client_create(cfg, &mut out) };
        (r, out)
    }

    #[test]
    fn a_config_from_a_newer_header_is_accepted_only_with_a_zero_tail() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        // The config followed by revision "2" fields this library does not know.
        #[repr(C)]
        struct Newer {
            cfg: gf_client_config,
            future: [u8; 16],
        }
        let mut n = Newer {
            cfg: config(h, d, k),
            future: [0; 16],
        };
        n.cfg.struct_size = size_of::<Newer>() as u32;
        // `cfg` is `Newer`'s first field: a pointer to the whole of `n`, so its
        // provenance covers the bytes past `cfg` that `struct_size` claims.
        let p = std::ptr::addr_of!(n).cast::<gf_client_config>();
        let mut out: *mut gf_client = std::ptr::null_mut();
        // SAFETY: `p` points at all of `n`, which is `struct_size` bytes.
        assert_eq!(unsafe { gf_client_create(p, &mut out) }, gf_result::GF_OK);
        // SAFETY: created just above.
        unsafe { gf_client_destroy(out) };
        n.future[3] = 1;
        // `cfg` is `Newer`'s first field: a pointer to the whole of `n`, so its
        // provenance covers the bytes past `cfg` that `struct_size` claims.
        let p = std::ptr::addr_of!(n).cast::<gf_client_config>();
        let mut out: *mut gf_client = std::ptr::null_mut();
        assert_eq!(
            // SAFETY: as above: `p` still covers `struct_size` bytes of `n`.
            unsafe { gf_client_create(p, &mut out) },
            gf_result::GF_ERR_INVALID,
            "a nonzero field this library does not know must be refused, not ignored"
        );
        assert!(out.is_null());
    }

    #[test]
    fn display_and_control_url_reach_the_config_and_are_validated() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let mut cfg = config(h, d, k);
        let url = c"http://127.0.0.1:18080";
        cfg.control_url = url.as_ptr();
        cfg.display = gf_display {
            max_width: 1920,
            max_height: 1080,
            scale_milli: 1000,
            mm_width: 0,
            mm_height: 0,
        };
        let (r, c) = created(&cfg);
        assert_eq!(r, gf_result::GF_OK);
        // SAFETY: created just above.
        unsafe { gf_client_destroy(c) };

        // A known display with a zero scale would divide by zero server-side.
        cfg.display.scale_milli = 0;
        assert_eq!(created(&cfg).0, gf_result::GF_ERR_INVALID);
        // No display (zero size) needs no scale.
        cfg.display = gf_display {
            max_width: 0,
            max_height: 0,
            scale_milli: 0,
            mm_width: 0,
            mm_height: 0,
        };
        let (r, c) = created(&cfg);
        assert_eq!(r, gf_result::GF_OK);
        // SAFETY: created just above.
        unsafe { gf_client_destroy(c) };
        // A control URL that is not UTF-8 is refused, not guessed at.
        let bad = [0xffu8, 0xfe, 0];
        cfg.control_url = bad.as_ptr().cast();
        assert_eq!(created(&cfg).0, gf_result::GF_ERR_INVALID);
    }

    /// What the host wrote in each field is what the native client is configured
    /// with: the previous test only sees that a config is accepted or refused.
    #[test]
    fn every_c_field_reaches_the_native_config() {
        let (h, d, k) = (c"host-1", c"/tmp/gf-capi-abi", c"tskey");
        let mods = [7u64, 9];
        let mut cfg = config(h, d, k);
        cfg.control_url = c"http://127.0.0.1:18080".as_ptr();
        cfg.supports_h264 = 1;
        cfg.indices_raw = 1;
        cfg.n_export_buffers = 5;
        cfg.n_preferred_modifiers = 2;
        cfg.preferred_modifiers = mods.as_ptr();
        cfg.display = gf_display {
            max_width: 2560,
            max_height: 1440,
            scale_milli: 2000,
            mm_width: 700,
            mm_height: 400,
        };
        // SAFETY: every pointer in `cfg` is live for this test.
        let got = unsafe { config_from_c(&cfg) }.expect("valid");
        assert_eq!(got.hostname, "host-1");
        assert_eq!(got.authkey, "tskey");
        assert_eq!(got.control_url.as_deref(), Some("http://127.0.0.1:18080"));
        assert!(got.supports_h264);
        assert_eq!(got.n_export_buffers, 5);
        assert_eq!(got.preferred_modifiers, vec![7, 9]);
        let disp = got.display.expect("a display");
        assert_eq!(
            (disp.max_width, disp.max_height, disp.scale_milli),
            (2560, 1440, 2000)
        );
        assert!(!got.debug_map_frames);
        assert_eq!(
            got.gpu.dump,
            ghostframe_client_native::GpuOptions::for_embedded_library(|_| None).dump,
            "a C embedder never gets the dumps"
        );

        // Null and empty both mean tsnet's default.
        cfg.control_url = std::ptr::null();
        // SAFETY: as above.
        assert_eq!(unsafe { config_from_c(&cfg) }.unwrap().control_url, None);
        cfg.control_url = c"".as_ptr();
        // SAFETY: as above.
        assert_eq!(unsafe { config_from_c(&cfg) }.unwrap().control_url, None);
    }

    #[test]
    fn the_display_maps_field_for_field() {
        let got = display_from_c(&gf_display {
            max_width: 3840,
            max_height: 2160,
            scale_milli: 1500,
            mm_width: 600,
            mm_height: 340,
        })
        .unwrap()
        .expect("a display");
        assert_eq!(
            (
                got.max_width,
                got.max_height,
                got.scale_milli,
                got.mm_width,
                got.mm_height
            ),
            (3840, 2160, 1500, 600, 340)
        );
    }

    #[test]
    fn a_flag_byte_other_than_zero_or_one_is_a_flag_not_undefined_behaviour() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let mut cfg = config(h, d, k);
        cfg.supports_h264 = 0xA5;
        cfg.indices_raw = 2;
        let (r, c) = created(&cfg);
        assert_eq!(r, gf_result::GF_OK);
        // SAFETY: created just above.
        unsafe { gf_client_destroy(c) };
    }

    /// A caller whose `gf_event` is bigger than this library's (a newer header)
    /// gets the part this library knows, and nothing beyond it is touched.
    #[test]
    fn an_event_struct_from_a_newer_header_gets_only_the_known_prefix() {
        #[repr(C)]
        struct Wrapper {
            ev: gf_event,
            canary: [u8; 64],
        }
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let (r, c) = created(&config(h, d, k));
        assert_eq!(r, gf_result::GF_OK);
        // SAFETY: `c` is live until destroyed below.
        let handle = unsafe { &*c };
        handle.events.push(ClientEvent::Resized {
            width: 640,
            height: 480,
        });
        // SAFETY: all-zero is a valid gf_event; the canary is plain bytes.
        let mut w: Wrapper = unsafe { std::mem::zeroed() };
        w.canary = [0xAA; 64];
        w.ev.struct_size = size_of::<Wrapper>() as u32;
        // SAFETY: `w` is `struct_size` bytes.
        let r = unsafe { gf_client_next_event(c, &mut w.ev) };
        assert_eq!(r, gf_result::GF_OK);
        assert_eq!((w.ev.width, w.ev.height), (640, 480));
        assert_eq!(w.ev.kind, gf_event_type::GF_EVENT_RESIZED);
        assert_eq!(
            w.ev.struct_size as usize,
            size_of::<gf_event>(),
            "struct_size says how many bytes were written"
        );
        assert_eq!(
            w.canary, [0xAA; 64],
            "bytes past the known struct were written"
        );
        // SAFETY: last call on `c`.
        unsafe { gf_client_destroy(c) };
    }

    /// The padding of a `gf_event` is the library's zeroed local, not a stack
    /// leak: fill the caller's memory with 0xAA first and look at what is left.
    #[test]
    fn an_event_leaves_no_uninitialised_padding_behind() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let (r, c) = created(&config(h, d, k));
        assert_eq!(r, gf_result::GF_OK);
        // SAFETY: `c` is live until destroyed below.
        unsafe { &*c }.events.push(ClientEvent::Connected);
        let mut aligned = std::mem::MaybeUninit::<gf_event>::uninit();
        // SAFETY: filling the whole struct with a pattern.
        unsafe {
            std::ptr::write_bytes(
                aligned.as_mut_ptr().cast::<u8>(),
                0xAA,
                size_of::<gf_event>(),
            )
        };
        let ev = aligned.as_mut_ptr();
        // SAFETY: a `u32` write inside the struct.
        unsafe { std::ptr::addr_of_mut!((*ev).struct_size).write(size_of::<gf_event>() as u32) };
        // SAFETY: `ev` is a writable gf_event-sized, aligned allocation.
        assert_eq!(unsafe { gf_client_next_event(c, ev) }, gf_result::GF_OK);
        // SAFETY: the library wrote the whole struct.
        let bytes = unsafe { std::slice::from_raw_parts(ev.cast::<u8>(), size_of::<gf_event>()) };
        // Tail padding after `disconnect_expected` (offset 276, 1 byte).
        assert!(
            bytes[277..].iter().all(|b| *b == 0),
            "padding bytes of the library's stack reached the caller: {:?}",
            &bytes[277..]
        );
        // SAFETY: last call on `c`.
        unsafe { gf_client_destroy(c) };
    }

    #[test]
    fn the_layout_is_pinned() {
        use std::mem::{offset_of, size_of};
        // The C check (ci/c-header-layout.c) pins the same numbers against the
        // generated header; these hold the Rust definitions to them.
        // Revision 1 ended at `damage`; the input-latency fields follow it.
        assert_eq!(GF_FRAME_SIZE_V1, 104);
        assert_eq!(size_of::<gf_frame>(), 120);
        assert_eq!(offset_of!(gf_frame, has_input_echo), 104);
        assert_eq!(offset_of!(gf_frame, input_latency_us), 108);
        assert_eq!(offset_of!(gf_frame, server_latency_us), 112);
        assert_eq!(offset_of!(gf_frame, echo_source), 116);
        assert_eq!(offset_of!(gf_frame, drm_modifier), 24);
        assert_eq!(offset_of!(gf_frame, drm_format), 32);
        assert_eq!(offset_of!(gf_frame, planes), 40);
        assert_eq!(offset_of!(gf_frame, damage), 96);
        assert_eq!(size_of::<gf_event>(), 280);
        assert_eq!(offset_of!(gf_event, width), 8);
        assert_eq!(size_of::<gf_client_config>(), 80);
        assert_eq!(offset_of!(gf_client_config, control_url), 56);
        assert_eq!(offset_of!(gf_client_config, display), 64);
        assert_eq!(size_of::<gf_result>(), 4);
        assert_eq!(size_of::<gf_event_type>(), 4);
        assert_eq!(size_of::<gf_handle_type>(), 4);
    }

    /// The version macros of the generated header are the crate's version, and
    /// `GF_ABI_VERSION` there is the constant the library reports.
    #[test]
    fn the_header_macros_match_the_library() {
        let header = include_str!("../include/ghostframe_client.h");
        let define = |name: &str| -> u32 {
            header
                .lines()
                .find_map(|l| l.strip_prefix(&format!("#define {name} ")))
                .unwrap_or_else(|| panic!("{name} is not defined in the header"))
                .trim()
                .parse()
                .expect("a number")
        };
        let (mut a, mut b, mut c) = (0u32, 0u32, 0u32);
        // SAFETY: three writable u32.
        unsafe { gf_version(&mut a, &mut b, &mut c) };
        assert_eq!(
            (
                define("GF_VERSION_MAJOR"),
                define("GF_VERSION_MINOR"),
                define("GF_VERSION_PATCH")
            ),
            (a, b, c)
        );
        assert_eq!(define("GF_ABI_VERSION"), gf_abi_version());
    }
    fn published(
        latency: Option<ghostframe_client_native::InputLatency>,
    ) -> ghostframe_client_native::PublishedFrame {
        ghostframe_client_native::PublishedFrame {
            frame_id: 7,
            buffer_id: 1,
            damage: Vec::new(),
            since_previous: None,
            width: 64,
            height: 32,
            modifier: 0,
            drm_format: 0x3432_5241,
            fd: -1,
            planes: Vec::new(),
            input_latency: latency,
        }
    }

    fn emitted(
        c: *const gf_client,
        pf: ghostframe_client_native::PublishedFrame,
        out: *mut gf_frame,
        claimed: usize,
    ) -> gf_result {
        // SAFETY: `c` is live (the caller destroys it after).
        let handle = unsafe { &*c };
        let guard = handle.read().expect("not connecting");
        emit_frame(handle, &guard, pf, out, claimed)
    }

    /// The latency of an echoed input reaches the host in the frame that
    /// presented it, and a frame that answers no input says so.
    #[test]
    fn gf_frame_carries_input_latency() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let (r, c) = created(&config(h, d, k));
        assert_eq!(r, gf_result::GF_OK);
        let echoed = ghostframe_client_native::InputLatency {
            total_us: 31_000,
            server_us: 4_500,
            echo_source: 1,
            frame_seq: 12,
            input_echo: 800,
            stages: [2_000, 2_500],
        };
        // SAFETY: all-zero is a valid gf_frame (the bool is false).
        let mut fr: gf_frame = unsafe { std::mem::zeroed() };
        fr.struct_size = size_of::<gf_frame>() as u32;
        assert_eq!(
            emitted(c, published(Some(echoed)), &mut fr, size_of::<gf_frame>()),
            gf_result::GF_OK
        );
        assert!(fr.has_input_echo);
        assert_eq!(
            (fr.input_latency_us, fr.server_latency_us, fr.echo_source),
            (31_000, 4_500, 1)
        );

        // SAFETY: as above.
        let mut quiet: gf_frame = unsafe { std::mem::zeroed() };
        quiet.struct_size = size_of::<gf_frame>() as u32;
        assert_eq!(
            emitted(c, published(None), &mut quiet, size_of::<gf_frame>()),
            gf_result::GF_OK
        );
        assert!(!quiet.has_input_echo);
        assert_eq!(
            (
                quiet.input_latency_us,
                quiet.server_latency_us,
                quiet.echo_source
            ),
            (0, 0, 0)
        );
        // SAFETY: last call on `c`.
        unsafe { gf_client_destroy(c) };
    }

    /// A caller built against the header before the latency fields promised
    /// `GF_FRAME_SIZE_V1` bytes: it is accepted, and not one byte past it is
    /// written (a canary sits right behind its struct).
    #[test]
    fn a_frame_struct_from_the_older_header_is_not_written_past_its_end() {
        let (h, d, k) = (c"t", c"/tmp/gf-capi-abi", c"");
        let (r, c) = created(&config(h, d, k));
        assert_eq!(r, gf_result::GF_OK);
        let echoed = ghostframe_client_native::InputLatency {
            total_us: 1,
            server_us: 2,
            echo_source: 1,
            frame_seq: 3,
            input_echo: 4,
            stages: [5, 6],
        };
        // 8-aligned storage with the canary behind the old struct.
        let mut buf = [0u64; (GF_FRAME_SIZE_V1 + 32) / 8];
        let base = buf.as_mut_ptr().cast::<u8>();
        // SAFETY: `buf` is GF_FRAME_SIZE_V1 + 32 bytes.
        unsafe {
            std::ptr::write_bytes(base.add(GF_FRAME_SIZE_V1), 0xAA, 32);
            base.cast::<u32>().write(GF_FRAME_SIZE_V1 as u32);
        }
        let out = base.cast::<gf_frame>();
        // SAFETY: `out` is aligned and the struct_size it claims is in `buf`.
        let claimed = unsafe { abi::claimed_out_size(out, GF_FRAME_SIZE_V1) }.expect("accepted");
        assert_eq!(claimed, GF_FRAME_SIZE_V1);
        assert_eq!(
            emitted(c, published(Some(echoed)), out, claimed),
            gf_result::GF_OK
        );
        // SAFETY: reading back the bytes of `buf`.
        let bytes = unsafe { std::slice::from_raw_parts(base, GF_FRAME_SIZE_V1 + 32) };
        assert_eq!(
            bytes[GF_FRAME_SIZE_V1..],
            [0xAA; 32],
            "the library wrote past the older caller's struct"
        );
        assert_eq!(
            u32::from_ne_bytes(bytes[..4].try_into().unwrap()) as usize,
            GF_FRAME_SIZE_V1,
            "struct_size says what was written"
        );
        // And through the public call: the older size is a valid claim (no
        // frame is ready, so GF_AGAIN, not GF_ERR_INVALID).
        // SAFETY: the older struct is `struct_size` bytes.
        let r = unsafe { gf_client_acquire_frame(c, out) };
        assert_eq!(r, gf_result::GF_AGAIN);
        // SAFETY: last call on `c`.
        unsafe { gf_client_destroy(c) };
    }
}
