// SPDX-License-Identifier: AGPL-3.0-or-later
//! Why an [`IoBridge`](super::IoBridge) could not start or stopped.
//!
//! One variant per source, so a caller matches instead of reading text or
//! calling `downcast_ref`: "no GPU" is [`BridgeError::NoGpu`], "the tailnet
//! refused" is [`BridgeError::Ghostbridge`], a QUIC or TLS setup failure is
//! [`BridgeError::Quic`]. Every variant is `Send + Sync`.
//!
//! The `Display` text of each variant is a stable contract: journal lines and the
//! e2e harness match on its substrings, so change it only together with them.

use std::io;

use crate::capture::gpu_pipeline::GpuError;
use crate::transport::ghostbridge::{GhostbridgeError, WebServerError, WhoIsError};
use crate::transport::quic::QuicSetupError;

/// Why the bridge failed to start, or ended its event loop with an error.
///
/// `#[non_exhaustive]`: two variants exist only under the test harness
/// features, so an exhaustive `match` elsewhere would build in one feature set
/// and not in another.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum BridgeError {
    /// The host has no usable Vulkan compute device. The server has no
    /// software path, so it refuses to start rather than drop every frame.
    #[error(
        "no usable GPU: the server needs a Vulkan compute device and has no software path ({0})"
    )]
    NoGpu(GpuError),
    /// A ghostbridge (tailnet) call failed. Match
    /// [`GhostbridgeError::Ffi`] to tell "needs login" from the rest.
    #[error(transparent)]
    Ghostbridge(#[from] GhostbridgeError),
    /// The tailnet web server could not start.
    #[error(transparent)]
    WebServer(#[from] WebServerError),
    /// The QUIC listener's certificate, TLS or crypto setup failed.
    #[error(transparent)]
    Quic(#[from] QuicSetupError),
    /// An I/O error on the ghostbridge socket or in the event loop.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The node could not say who owns it. Fail closed: no access policy, no
    /// start.
    #[error(
        "cannot determine this node's tailnet identity ({0}); refusing to start \
         without an access policy"
    )]
    Identity(WhoIsError),
    /// The tailnet node reported no IP address to bind the listener to.
    #[error("tsnet node reported no tailnet IPs")]
    NoTailnetIp,
    /// The listen address has no valid port.
    #[error("invalid listen_addr: {0}")]
    ListenAddr(String),
    /// A bridge with a tsnet handle has no access policy: a wiring bug, and a
    /// web server started anyway would serve nobody.
    #[error("IoBridge has a tsnet handle but no access policy")]
    NoAccessPolicy,
    /// The frame worker thread stopped or answered out of order. The text
    /// carries the worker's panic message when it recorded one.
    #[error("{0}")]
    FrameWorker(String),
    /// A stepped bridge took too many turns without going idle.
    #[cfg(any(test, feature = "browserless-harness"))]
    #[error("the bridge took {0} turns without going idle")]
    NotIdle(usize),
    /// A stepped turn went `Pending` after its `select!` had picked an arm:
    /// stepping would drop the rest of the handler.
    #[cfg(any(test, feature = "browserless-harness"))]
    #[error(
        "the bridge's turn went Pending inside a handler (after its select! picked an arm): \
         stepping would drop the rest of the handler. A handler must not await anything \
         that is not ready, or this harness cannot step it"
    )]
    PendingInHandler,
}

impl BridgeError {
    /// A short stable name of the variant, for a structured log field.
    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::NoGpu(_) => "no_gpu",
            Self::Ghostbridge(_) => "ghostbridge",
            Self::WebServer(_) => "web_server",
            Self::Quic(_) => "quic",
            Self::Io(_) => "io",
            Self::Identity(_) => "identity",
            Self::NoTailnetIp => "no_tailnet_ip",
            Self::ListenAddr(_) => "listen_addr",
            Self::NoAccessPolicy => "no_access_policy",
            Self::FrameWorker(_) => "frame_worker",
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::NotIdle(_) => "not_idle",
            #[cfg(any(test, feature = "browserless-harness"))]
            Self::PendingInHandler => "pending_in_handler",
        }
    }
}
