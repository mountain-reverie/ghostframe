// SPDX-License-Identifier: MIT OR Apache-2.0
//! Queue depth on the channels between the library threads.
//!
//! The channels are unbounded on purpose. The net thread acknowledges tiles on
//! receipt, before decode, so a tile that reached the decode channel has
//! already been acknowledged and will not be sent again: dropping it on that
//! hop, or on decode to render, is silent permanent corruption. And a blocking
//! bounded send anywhere on the net, decode, render cycle can deadlock it
//! (render sends the net thread H.264 results) and stalls the acknowledgement
//! clock, which the server reads as path congestion. So nothing is dropped and
//! nothing blocks; instead the depth is *measured* ([`Backlog`]) and the net
//! thread ends the session loudly if the decode backlog passes
//! [`BACKLOG_CEILING_BYTES`], rather than letting the process be killed for
//! memory.
//!
//! [`counted`] makes a channel whose ends keep a [`Backlog`] up to date. Both
//! ends weigh a message with the same function ([`Weigh`]), so what the sender
//! adds is exactly what the receiver takes off, whichever thread sent it. A
//! message that weighs `None` (a control message) is not counted at all.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{
    self, Receiver, RecvError, RecvTimeoutError, SendError, Sender, TryRecvError,
};
use std::time::Duration;

use ghostframe_client_core::{Event as CoreEvent, TileData};

use crate::render_thread::RenderMsg;

/// The decode backlog, in queued bytes (see [`Weigh`]), past which the net thread ends the
/// session instead of queueing more. Several seconds of 8K CDF 5/3.
pub(crate) const BACKLOG_CEILING_BYTES: usize = 256 << 20;

/// How much one queued message holds, approximately: the message itself plus
/// the bytes its payload owns on the heap. Counting the message too matters for
/// the many small ones (a solid tile is four bytes of payload), which would
/// otherwise let the queue grow to several times the ceiling.
pub(crate) trait Weigh {
    /// `None` for a message that is not part of the measured flow.
    fn weight(&self) -> Option<usize>;
}

impl Weigh for CoreEvent {
    fn weight(&self) -> Option<usize> {
        Some(
            size_of::<CoreEvent>()
                + match self {
                    CoreEvent::TileReady { rgba, .. } => rgba.len(),
                    CoreEvent::NeedsH264 { payload, .. } => payload.len(),
                    CoreEvent::TilePayload { data, .. } => match data {
                        TileData::Solid(_) => 4,
                        TileData::PalRle { indices, .. } => indices.len(),
                        TileData::Cdf53 { bit_planes, .. } => bit_planes.len(),
                        TileData::Cdf53Wire { streams, .. } => streams.len(),
                    },
                    CoreEvent::PaletteUpdated { colors, .. } => colors.len() * 4,
                    CoreEvent::FrameDimensions { .. }
                    | CoreEvent::DecodeError { .. }
                    | CoreEvent::InputEcho(_)
                    | CoreEvent::Evicted { .. } => 0,
                },
        )
    }
}

impl Weigh for RenderMsg {
    fn weight(&self) -> Option<usize> {
        match self {
            RenderMsg::Core(ev) => ev.weight(),
            // The pixels are in the render thread's upload slab, which exists
            // whether or not anything is queued: the message alone is new.
            RenderMsg::SlabTile { .. } => Some(size_of::<RenderMsg>()),
            // The host's and the decoder's own messages: not decode output.
            RenderMsg::Release(_)
            | RenderMsg::DebugMapFrame(..)
            | RenderMsg::H264FramesReady
            | RenderMsg::Redraw
            | RenderMsg::Presentation(_)
            | RenderMsg::Shutdown => None,
        }
    }
}

/// Depth of one channel: messages and payload bytes queued now, and the most
/// of each since the peaks were last taken.
#[derive(Default)]
pub(crate) struct Backlog {
    events: AtomicUsize,
    bytes: AtomicUsize,
    peak_events: AtomicUsize,
    peak_bytes: AtomicUsize,
}

/// A reading of a [`Backlog`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BacklogReading {
    pub(crate) events: usize,
    pub(crate) bytes: usize,
    pub(crate) peak_events: usize,
    pub(crate) peak_bytes: usize,
}

impl Backlog {
    /// A message of `bytes` was queued.
    pub(crate) fn sent(&self, bytes: usize) {
        let events = self.events.fetch_add(1, Ordering::Relaxed) + 1;
        let total = self.bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
        self.peak_events.fetch_max(events, Ordering::Relaxed);
        self.peak_bytes.fetch_max(total, Ordering::Relaxed);
    }

    /// A message of `bytes` was taken off. Saturating, so a mismatch can never
    /// wrap the count into the ceiling.
    pub(crate) fn received(&self, bytes: usize) {
        let _ = self
            .events
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(1))
            });
        let _ = self
            .bytes
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                Some(n.saturating_sub(bytes))
            });
    }

    /// Payload bytes queued now.
    pub(crate) fn bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    /// The depth now and the peaks since the last call; the peaks restart from
    /// the depth now.
    pub(crate) fn take_reading(&self) -> BacklogReading {
        let events = self.events.load(Ordering::Relaxed);
        let bytes = self.bytes.load(Ordering::Relaxed);
        BacklogReading {
            events,
            bytes,
            peak_events: self.peak_events.swap(events, Ordering::Relaxed).max(events),
            peak_bytes: self.peak_bytes.swap(bytes, Ordering::Relaxed).max(bytes),
        }
    }
}

/// The sending end of a [`counted`] channel.
pub(crate) struct CountedTx<T: Weigh> {
    tx: Sender<T>,
    backlog: Arc<Backlog>,
}

impl<T: Weigh> Clone for CountedTx<T> {
    fn clone(&self) -> Self {
        Self {
            tx: self.tx.clone(),
            backlog: Arc::clone(&self.backlog),
        }
    }
}

impl<T: Weigh> CountedTx<T> {
    /// [`Sender::send`], counted. The depth goes up before the message is
    /// queued, so a receiver that takes it at once never sees it uncounted.
    pub(crate) fn send(&self, msg: T) -> Result<(), SendError<T>> {
        let weight = msg.weight();
        if let Some(w) = weight {
            self.backlog.sent(w);
        }
        self.tx.send(msg).inspect_err(|_| {
            if let Some(w) = weight {
                self.backlog.received(w);
            }
        })
    }

    pub(crate) fn backlog(&self) -> &Arc<Backlog> {
        &self.backlog
    }
}

/// The receiving end of a [`counted`] channel.
pub(crate) struct CountedRx<T: Weigh> {
    rx: Receiver<T>,
    backlog: Arc<Backlog>,
}

impl<T: Weigh> CountedRx<T> {
    fn taken(&self, msg: &T) {
        if let Some(w) = msg.weight() {
            self.backlog.received(w);
        }
    }

    pub(crate) fn recv(&self) -> Result<T, RecvError> {
        let msg = self.rx.recv()?;
        self.taken(&msg);
        Ok(msg)
    }

    pub(crate) fn try_recv(&self) -> Result<T, TryRecvError> {
        let msg = self.rx.try_recv()?;
        self.taken(&msg);
        Ok(msg)
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<T, RecvTimeoutError> {
        let msg = self.rx.recv_timeout(timeout)?;
        self.taken(&msg);
        Ok(msg)
    }

    /// [`Receiver::try_iter`], counted: what is queued now. For tests.
    #[cfg(test)]
    pub(crate) fn try_iter(&self) -> impl Iterator<Item = T> + '_ {
        std::iter::from_fn(|| self.try_recv().ok())
    }

    pub(crate) fn backlog(&self) -> &Arc<Backlog> {
        &self.backlog
    }
}

/// An unbounded channel whose depth is measured. See the module docs for why
/// it is not bounded.
pub(crate) fn counted<T: Weigh>() -> (CountedTx<T>, CountedRx<T>) {
    let (tx, rx) = mpsc::channel();
    let backlog = Arc::new(Backlog::default());
    (
        CountedTx {
            tx,
            backlog: Arc::clone(&backlog),
        },
        CountedRx { rx, backlog },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(len: usize) -> CoreEvent {
        CoreEvent::TileReady {
            frame_seq: 0,
            tile_x: 0,
            tile_y: 0,
            rgba: vec![0; len],
        }
    }

    fn w(len: usize) -> usize {
        tile(len).weight().unwrap()
    }

    #[test]
    fn what_the_sender_adds_the_receiver_takes_off() {
        let (tx, rx) = counted::<CoreEvent>();
        let (big, small) = (w(100), w(50));
        assert!(
            big > small && small > 50,
            "premise: the message itself is counted"
        );
        tx.send(tile(100)).unwrap();
        tx.send(tile(50)).unwrap();
        let r = tx.backlog().take_reading();
        assert_eq!((r.events, r.bytes), (2, big + small));
        assert_eq!((r.peak_events, r.peak_bytes), (2, big + small));

        rx.try_recv().unwrap();
        let r = rx.backlog().take_reading();
        assert_eq!((r.events, r.bytes), (1, small));
        // The peak since the last reading restarted from what was queued then.
        assert_eq!((r.peak_events, r.peak_bytes), (2, big + small));
        rx.recv().unwrap();
        let r = rx.backlog().take_reading();
        assert_eq!((r.events, r.bytes), (0, 0));
        assert_eq!((r.peak_events, r.peak_bytes), (1, small));
    }

    #[test]
    fn a_send_that_fails_leaves_no_trace() {
        let (tx, rx) = counted::<CoreEvent>();
        drop(rx);
        assert!(tx.send(tile(100)).is_err());
        assert_eq!(tx.backlog().take_reading().events, 0);
        assert_eq!(tx.backlog().bytes(), 0);
    }

    #[test]
    fn control_messages_are_not_counted_and_a_mismatch_cannot_wrap() {
        let (tx, rx) = counted::<RenderMsg>();
        tx.send(RenderMsg::Redraw).unwrap();
        tx.send(RenderMsg::Release(1)).unwrap();
        assert_eq!(tx.backlog().take_reading().events, 0);
        tx.send(RenderMsg::Core(tile(8))).unwrap();
        assert_eq!(tx.backlog().take_reading().events, 1);
        for _ in 0..3 {
            rx.try_recv().unwrap();
        }
        assert_eq!(rx.backlog().take_reading().events, 0);

        // More taken off than was ever added (a bug elsewhere) saturates.
        rx.backlog().received(1 << 40);
        assert_eq!(rx.backlog().bytes(), 0);
    }
}
