// SPDX-License-Identifier: AGPL-3.0-or-later
//! What `ghostframe-bench` reads from the server side, under the `bench-api` feature. The codec
//! and protocol items are `ghostframe-protocol`'s, re-exported so the bench needs one dependency.
//! Everything else in `ghostframe-lib` is `pub(crate)`.

pub use crate::config::{DiagnosticsConfig, EmitterConfig};
pub use crate::tile::DirtyTracker;
pub use crate::transport::ghostbridge::{
    encode_frame, encode_frame_append, encode_frame_into, parse_frame_rest,
};
pub use crate::transport::reliable_emitter::traits::{DatagramSender, SendOutcome};
pub use crate::transport::reliable_emitter::{EmitKey, ReliableTileEmitter};
pub use crate::transport::scheduler::{Scheduler, TileWork, WorkState};
pub use ghostframe_protocol::codec::{cdf53, pal_rle, solid};
pub use ghostframe_protocol::protocol;
pub use ghostframe_protocol::record;
pub use ghostframe_protocol::tile::{BPP, TILE_SIZE};
