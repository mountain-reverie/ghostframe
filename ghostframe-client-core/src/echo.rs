// SPDX-License-Identifier: MIT OR Apache-2.0
//! Input-to-display latency (spec section 8.3-8.4).
//!
//! The server echoes the `client_time_us` of an INPUT it injected on the first
//! changed frame after it, in that frame's FRAME_INFO (`input_echo`, with the
//! server's own `stages`). The core turns that into an [`crate::event::Event::InputEcho`]. The
//! platform, which alone knows when a frame's content reaches the screen, feeds
//! it to an [`EchoTracker`] and asks, at each presentation, what the latency was.
//! Nothing here reads a clock: the platform passes its own `now_us`, on the same
//! monotonic clock it stamps INPUT from, so no clock sync is needed.
//!
//! This is the library's heuristic ("first changed frame after"), not proven
//! causality, unless `echo_source` says the embedder named the frame.

use std::collections::VecDeque;

use crate::input::client_time_us_from;

/// A FRAME_INFO that carried an echo: which input it answers and what the
/// server spent on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameEcho {
    /// The frame whose content first shows the input's effect.
    pub frame_seq: u32,
    /// The INPUT's `client_time_us`, verbatim.
    pub input_echo: u32,
    /// Microseconds: input injected to capture start; capture start to this
    /// FRAME_INFO being built.
    pub stages: [u32; 2],
    /// 0 the library's heuristic, 1 the embedder named the frame.
    pub echo_source: u8,
}

/// The latency of one echoed input, measured when its frame first presented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputLatency {
    /// Input stamped to its frame's content presented, on the client clock.
    pub total_us: u32,
    /// `sum(stages)`: the server's share (queueing and pacing excluded).
    pub server_us: u32,
    /// `FrameEcho::echo_source`.
    pub echo_source: u8,
    /// The echoed frame's `frame_seq`.
    pub frame_seq: u32,
    /// The echoed input's `client_time_us`, verbatim.
    pub input_echo: u32,
    /// `FrameEcho::stages`, preserved for trace timelines.
    pub stages: [u32; 2],
}

impl InputLatency {
    /// `total_us` minus `server_us`: network and client. Saturating, since two
    /// clocks and a coarse stage sum can disagree by a little.
    pub fn network_and_client_us(&self) -> u32 {
        self.total_us.saturating_sub(self.server_us)
    }
}

/// Echoes held while their content is not yet on screen. An input with no
/// visible effect has none; a frame that never arrives leaves one behind, so
/// the memory is bounded and the oldest goes first.
const MAX_HELD_ECHOES: usize = 16;

#[derive(Debug, Clone, Copy)]
struct Held {
    echo: FrameEcho,
    /// Content of `echo.frame_seq` has been applied to the picture.
    applied: bool,
    /// Client trace capture window that applied the content, when known.
    #[cfg(not(target_arch = "wasm32"))]
    trace_epoch: Option<u64>,
}

/// Matches echoes to the presentation of their frame's content.
#[derive(Debug, Default)]
pub struct EchoTracker {
    held: VecDeque<Held>,
}

impl EchoTracker {
    /// An [`crate::event::Event::InputEcho`] arrived. Attribution is best effort: normally it
    /// precedes its frame's content; FRAME_INFO is not retransmitted, so one that
    /// arrives after the content was presented is simply not measured, and an
    /// echo whose content never comes (a lost frame, or a session that ended)
    /// stays held until 16 newer ones push it out, so it must not be read as a
    /// measurement of a later session.
    pub fn note(&mut self, echo: FrameEcho) {
        if self.held.len() >= MAX_HELD_ECHOES {
            self.held.pop_front();
        }
        self.held.push_back(Held {
            echo,
            applied: false,
            #[cfg(not(target_arch = "wasm32"))]
            trace_epoch: None,
        });
    }

    /// Content of `frame_seq` (a tile drawn, an H.264 picture handed over) was
    /// applied to the picture that the next [`EchoTracker::presented`] shows.
    pub fn content_applied(&mut self, frame_seq: u32) {
        for h in &mut self.held {
            if h.echo.frame_seq == frame_seq {
                h.applied = true;
            }
        }
    }

    /// Like [`EchoTracker::content_applied`], retaining the trace capture
    /// window that applied the content so a later presentation can reject an
    /// echo from an earlier window.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn content_applied_in_epoch(&mut self, frame_seq: u32, trace_epoch: u64) {
        for h in &mut self.held {
            if h.echo.frame_seq == frame_seq {
                h.applied = true;
                h.trace_epoch = Some(trace_epoch);
            }
        }
    }

    /// The picture was presented at `now_us` (the client's monotonic clock, the
    /// one INPUT is stamped from). Returns the latency of every echo whose
    /// content this presentation is the first to show, oldest first, and
    /// forgets them.
    pub fn presented(&mut self, now_us: u64) -> Vec<InputLatency> {
        #[cfg(target_arch = "wasm32")]
        {
            let now = client_time_us_from(now_us);
            let mut out = Vec::new();
            self.held.retain(|h| {
                if !h.applied {
                    return true;
                }
                out.push(InputLatency {
                    total_us: now.wrapping_sub(h.echo.input_echo),
                    server_us: h.echo.stages[0].saturating_add(h.echo.stages[1]),
                    echo_source: h.echo.echo_source,
                    frame_seq: h.echo.frame_seq,
                    input_echo: h.echo.input_echo,
                    stages: h.echo.stages,
                });
                false
            });
            out
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.presented_with_epoch(now_us)
                .into_iter()
                .map(|(latency, _)| latency)
                .collect()
        }
    }

    /// Like [`EchoTracker::presented`], pairing each latency with the trace
    /// capture window in which its content was applied.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn presented_with_epoch(&mut self, now_us: u64) -> Vec<(InputLatency, Option<u64>)> {
        let now = client_time_us_from(now_us);
        let mut out = Vec::new();
        self.held.retain(|h| {
            if !h.applied {
                return true;
            }
            out.push((
                InputLatency {
                    total_us: now.wrapping_sub(h.echo.input_echo),
                    server_us: h.echo.stages[0].saturating_add(h.echo.stages[1]),
                    echo_source: h.echo.echo_source,
                    frame_seq: h.echo.frame_seq,
                    input_echo: h.echo.input_echo,
                    stages: h.echo.stages,
                },
                h.trace_epoch,
            ));
            false
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo(frame_seq: u32, input_echo: u32) -> FrameEcho {
        FrameEcho {
            frame_seq,
            input_echo,
            stages: [300, 200],
            echo_source: 0,
        }
    }

    #[test]
    fn total_wraps_with_the_clock() {
        let mut t = EchoTracker::default();
        t.note(echo(1, u32::MAX - 10));
        t.content_applied(1);
        let got = t.presented(0x1_0000_0000 + 90);
        assert_eq!(got[0].total_us, 101, "stamp near the wrap, present past it");
        assert_eq!(got[0].frame_seq, 1);
        assert_eq!(got[0].input_echo, u32::MAX - 10);
        assert_eq!(got[0].stages, [300, 200]);
        assert_eq!(got[0].echo_source, 0);
    }

    #[test]
    fn content_of_another_frame_does_not_present_the_echo() {
        let mut t = EchoTracker::default();
        t.note(echo(1, 0));
        t.content_applied(2);
        assert!(t.presented(1_000).is_empty());
    }

    #[test]
    fn presented_with_epoch_keeps_the_content_window() {
        let mut t = EchoTracker::default();
        t.note(echo(3, 0));
        t.content_applied_in_epoch(3, 7);
        let got = t.presented_with_epoch(1_000);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].0.frame_seq, 3);
        assert_eq!(got[0].1, Some(7));
    }

    #[test]
    fn held_echoes_are_bounded() {
        let mut t = EchoTracker::default();
        for s in 0..(MAX_HELD_ECHOES as u32 + 5) {
            t.note(echo(s, 0));
        }
        t.content_applied(0);
        assert!(t.presented(1).is_empty(), "the oldest was pushed out");
        t.content_applied(MAX_HELD_ECHOES as u32 + 4);
        assert_eq!(t.presented(1).len(), 1);
    }
}
