// SPDX-License-Identifier: MIT OR Apache-2.0
//! The seam between the client library and a display server.
//!
//! Two backends implement this: Wayland (smithay-client-toolkit) and X11
//! (x11rb + DRI3). They are deliberately NOT symmetric in maintenance cost --
//! Wayland is mostly third-party, X11 is hand-written -- and that is accepted
//! rather than equalised.

pub mod wayland;
pub mod x11;

use std::os::fd::RawFd;

use ghostframe_client_native::PublishedFrame;

use crate::geometry::Placement;

/// What the showcase needs from a display server.
pub trait Backend {
    /// Present `frame` at `placement`.
    ///
    /// The dmabuf fd and plane layout come straight from the library, which
    /// recycles a small fixed set of buffers -- cache any per-`buffer_id`
    /// import rather than re-importing per frame.
    fn present(&mut self, frame: &PublishedFrame, placement: &Placement)
    -> Result<(), WindowError>;

    /// Drain input and window events since the last call. Must not block.
    fn poll_events(&mut self) -> Result<Vec<WindowEvent>, WindowError>;

    fn minimize(&mut self) -> Result<(), WindowError>;

    /// Current surface size, for recomputing the `Placement`.
    fn output_size(&self) -> (u32, u32);

    /// A pollable fd, so the caller can wait on the display server and the
    /// client's event fd together instead of spinning.
    fn event_fd(&self) -> RawFd;

    /// DRM format modifiers this backend's compositor prefers for imported
    /// dmabufs, in priority order, for feeding into
    /// `ghostframe_client_native::Config::preferred_modifiers` before
    /// `Client::new`. Empty means "no preference" -- the render thread's
    /// export ring falls back to `DRM_FORMAT_MOD_LINEAR`, which is exactly
    /// right for X11 (no such negotiation exists there) and for a Wayland
    /// compositor that hasn't advertised any.
    fn preferred_dmabuf_modifiers(&self) -> Vec<u64> {
        Vec::new()
    }

    /// Whether this backend hands an export buffer back only when the display
    /// server says so, rather than when [`Backend::present`] returns.
    ///
    /// `false` (the default) means the caller may release a frame as soon as
    /// `present` returns. That is a race wherever the server keeps reading the
    /// buffer after the request is queued -- which X11 does, and which showed
    /// up as a flickering, partially-updated image: the export ring handed the
    /// buffer straight back and the next publish blitted into the one the
    /// server was still displaying.
    ///
    /// A backend returning `true` must report every presented frame through
    /// [`Backend::take_idle_frames`] exactly once, or the ring runs out of
    /// buffers and the window silently freezes. The caller keeps a watchdog
    /// for that, but the contract is the backend's.
    fn defers_buffer_release(&self) -> bool {
        false
    }

    /// Frames the display server has finished reading since the last call.
    ///
    /// Only meaningful when [`Backend::defers_buffer_release`] is `true`.
    /// Draining is destructive: a frame is reported once.
    fn take_idle_frames(&mut self) -> Vec<u32> {
        Vec::new()
    }

    /// The newest frame the display server reports as shown since the last
    /// call: (`CLOCK_MONOTONIC` nanoseconds, the output's refresh in
    /// nanoseconds), for `Client::presentation_feedback`, which latches the
    /// library's frame clock to the display. `None` (the default) for a
    /// backend that cannot tell; the library then paces itself.
    fn take_presentation(&mut self) -> Option<(u64, u32)> {
        None
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WindowEvent {
    Key {
        keysym: u32,
        down: bool,
    },
    PointerMotion {
        x: i32,
        y: i32,
    },
    PointerButton {
        x: i32,
        y: i32,
        button: u8,
        down: bool,
    },
    Wheel {
        dx: i16,
        dy: i16,
    },
    Resized {
        width: u32,
        height: u32,
    },
    CloseRequested,
    /// The window was exposed, so its contents may have been lost. The loop
    /// asks the client to republish the whole frame, since a static remote
    /// screen would otherwise never repaint it.
    Exposed,
    /// The window stopped receiving keyboard input. Keys held at that
    /// moment are released somewhere else, so their releases never arrive
    /// here; the loop releases them on the remote itself.
    FocusLost,
}

/// Errors surfaced by a [`Backend`] or by [`open`].
#[derive(Debug, thiserror::Error)]
pub enum WindowError {
    /// Neither `WAYLAND_DISPLAY` nor `DISPLAY` is set, so there is no
    /// display server to connect to. Names both variables: "no display" is
    /// a baffling message for a tool the caller just successfully logged
    /// into a tailnet with.
    #[error(
        "no display server found: neither WAYLAND_DISPLAY nor DISPLAY is set in the environment"
    )]
    NoDisplay,
    /// A display server was found, but this build can't talk to it yet.
    #[error("{0}")]
    Unsupported(String),
    /// The Wayland backend failed -- connecting, binding a required global,
    /// or a protocol-level error.
    #[error("wayland: {0}")]
    Wayland(String),
    /// The X11 backend failed -- connecting, a required extension (DRI3,
    /// Present, XKB) missing, or a protocol-level error.
    #[error("x11: {0}")]
    X11(String),
    /// A local I/O failure (fd setup, dmabuf import, ...).
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

/// Which backend [`open`] should construct, given what the environment
/// advertises. A pure function of the two display-server env vars, kept
/// separate from `open` so it can be unit-tested without touching real
/// process environment (and the env races that come with that under
/// parallel tests).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Selected {
    Wayland,
    X11,
}

fn select_backend(
    wayland_display: Option<&str>,
    display: Option<&str>,
) -> Result<Selected, WindowError> {
    if wayland_display.is_some() {
        Ok(Selected::Wayland)
    } else if display.is_some() {
        Ok(Selected::X11)
    } else {
        Err(WindowError::NoDisplay)
    }
}

/// Wayland if `WAYLAND_DISPLAY` is set, else X11 if `DISPLAY` is, else error.
pub fn open(title: &str) -> Result<Box<dyn Backend>, WindowError> {
    let wayland_display = std::env::var("WAYLAND_DISPLAY").ok();
    let display = std::env::var("DISPLAY").ok();

    match select_backend(wayland_display.as_deref(), display.as_deref())? {
        Selected::Wayland => Ok(Box::new(wayland::WaylandBackend::open(title)?)),
        Selected::X11 => Ok(Box::new(x11::X11Backend::open(title)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neither_var_set_names_both_in_the_error() {
        let err = select_backend(None, None).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("WAYLAND_DISPLAY"), "message was: {msg:?}");
        assert!(msg.contains("DISPLAY"), "message was: {msg:?}");
    }

    #[test]
    fn wayland_display_selects_wayland_even_if_display_is_also_set() {
        assert_eq!(
            select_backend(Some("wayland-0"), Some(":0")).unwrap(),
            Selected::Wayland
        );
    }

    #[test]
    fn only_display_selects_x11() {
        assert_eq!(select_backend(None, Some(":0")).unwrap(), Selected::X11);
    }

    #[test]
    fn only_wayland_display_selects_wayland() {
        assert_eq!(
            select_backend(Some("wayland-0"), None).unwrap(),
            Selected::Wayland
        );
    }
}
