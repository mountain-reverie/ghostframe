// SPDX-License-Identifier: AGPL-3.0-or-later
//! The e2e drivers' process-environment writes.
//!
//! `std::env::set_var` and `remove_var` are `unsafe` in edition 2024 because
//! libc's `environ` is not locked: std serialises the Rust callers of
//! `std::env`, but a C library that calls `getenv`/`setenv` itself (Mesa, libva,
//! a cgo resolver) races with a write. The drivers still configure each scene
//! through the process environment, because `scene.rs` forwards it into the
//! containers and the in-process Wayland client reads it.
//!
//! These two functions stay `unsafe` so that every caller states why its call
//! is sound. The callers are `codec_report` (one driver task, between awaited
//! scenes), `scroll_scene::run_scroll_run` (itself `unsafe`, called by its
//! example) and the showcase tests (serialised by a lock). A test that shares
//! its process with others and has no such lock must not call them.

use std::ffi::OsStr;

/// `std::env::set_var`.
///
/// # Safety
/// As for `std::env::set_var` in edition 2024: no other thread may access the
/// process environment other than through `std::env` for the duration of the
/// call (which excludes C and cgo callers of `getenv`/`setenv`).
pub unsafe fn set_env(key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
    // SAFETY: the caller upholds this function's contract.
    unsafe { std::env::set_var(key, value) };
}

/// `std::env::remove_var`.
///
/// # Safety
/// As for [`set_env`].
pub unsafe fn unset_env(key: impl AsRef<OsStr>) {
    // SAFETY: the caller upholds this function's contract.
    unsafe { std::env::remove_var(key) };
}
