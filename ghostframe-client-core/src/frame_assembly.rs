// SPDX-License-Identifier: MIT OR Apache-2.0
//! H.264 full-frame fragment reassembly.
//!
//! Port of the frame-level datagram branch in `main.ts` (~1326-1399): a
//! separate reassembly track from the per-tile pipeline, keyed by
//! `frame_seq` alone (there is exactly one in-flight H.264 access unit
//! per `frame_seq`). Fed with H264_FRAGMENT records.
//!
//! Safety: nothing here may panic on malformed/truncated/hostile input;
//! every ordering of sequence numbers is 32-bit serial arithmetic
//! (`ghostframe_protocol::seq`), never a plain `<`; the assembly map is
//! bounded by the same `latest - 2` eviction window used by the tile
//! pipeline, so it cannot grow unboundedly under a flood of distinct
//! `frame_seq` values.

use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::protocol::FRAME_FLAG_PAD;
use ghostframe_protocol::record::H264Fragment;
use ghostframe_protocol::seq;

use crate::event::Event;
use crate::h264_gate::{FrameDesc, RefuseCause, Verdict};
use crate::{ClientCore, MAX_FRAME_FRAGMENTS, MAX_H264_ACCESS_UNIT_BYTES};

/// How long an IDR assembly is exempt from the `latest - 2` window. The server
/// sends an IDR's fragments again on a loss verdict and holds its P frames back
/// until every fragment is acknowledged, so an IDR can legitimately complete
/// after newer frame sequence numbers have been seen (tile frames share the
/// sequence). Bounded in time and in count: a hostile peer cannot park more
/// than one of them (the newest; an older IDR is superseded by it), for this
/// long.
pub(crate) const IDR_EXEMPT_US: u64 = 2_000_000;

/// One in-progress full-frame (H.264 access unit) assembly.
pub(crate) struct FrameAssembly {
    pub header: FrameDesc,
    /// When the first fragment arrived (`now_us`), for the IDR window exemption.
    pub created_us: u64,
    pub fragments: Vec<Option<Vec<u8>>>,
    pub received: usize,
    /// Payload bytes buffered so far (bounded by `MAX_H264_ACCESS_UNIT_BYTES`).
    pub bytes: usize,
}

/// FRAME_INFO capture times held for frames that have not completed. Frames
/// that never reach the decoder (tile frames, lost ones) push the oldest out.
const MAX_HELD_CAPTURES: usize = 32;

impl ClientCore {
    /// Keep what FRAME_INFO says about its frame until the frame completes.
    pub(crate) fn note_frame_info(&mut self, info: &FrameInfo, events: &mut Vec<Event>) {
        if let Some(input_echo) = info.input_echo {
            events.push(Event::InputEcho(crate::echo::FrameEcho {
                frame_seq: info.frame_seq,
                input_echo,
                stages: info.stages.unwrap_or([0, 0]),
                echo_source: info
                    .echo_source
                    .unwrap_or(ghostframe_protocol::frame_info::ECHO_SOURCE_HEURISTIC),
            }));
        }
        let Some(capture_us) = info.capture_us else {
            return;
        };
        if self.frame_captures.len() >= MAX_HELD_CAPTURES {
            self.frame_captures.pop_front();
        }
        self.frame_captures.push_back((info.frame_seq, capture_us));
    }

    /// Feed one H264_FRAGMENT record through the H.264 frame-reassembly path
    /// (`main.ts` ~1326-1399). Malformed fragments are dropped silently.
    pub(crate) fn handle_frame_fragment(
        &mut self,
        frag: &H264Fragment<'_>,
        now_us: u64,
        events: &mut Vec<Event>,
    ) {
        let payload = frag.payload;
        let fh = FrameDesc::from(frag);
        let (frag_idx, frag_total) = (frag.frag_idx, frag.frag_total);

        // The bundle carrying a fragment is acknowledged on arrival
        // (`FecRx`), whatever becomes of the fragment. Anything the wire format
        // cannot express as a fragment is refused (CONTENT_REJECTED).
        if frag_idx >= frag_total || frag_total > MAX_FRAME_FRAGMENTS {
            self.reject_current_record();
            return;
        }
        // Probe padding is acknowledged (with its bundle) and nothing else: it names a
        // frame the receiver has already seen and must not touch its assembly.
        if fh.flags & FRAME_FLAG_PAD != 0 {
            return;
        }
        // A P-frame fragment of a frame at or before the newest one delivered
        // is moot: the decoder cannot go back, and a copy (a retransmission
        // that crossed its acknowledgement) of a single-fragment P frame would
        // complete it a second time and be decoded again. An IDR is judged
        // when it completes (below), because its late fragments are kept on
        // purpose (`IDR_EXEMPT_US`).
        if !fh.is_keyframe()
            && self
                .h264_gate
                .last_fed()
                .is_some_and(|last| !seq::is_newer(fh.frame_seq, last))
        {
            return;
        }
        // Drop datagrams for frames older than the eviction window, except the
        // fragments of an IDR that may still complete (see `IDR_EXEMPT_US`).
        if self
            .latest_full_frame_seq
            .is_some_and(|latest| seq::older_than_window(fh.frame_seq, latest, 2))
            && !self.idr_fragment_is_exempt(&fh, now_us)
        {
            return;
        }
        if self
            .latest_full_frame_seq
            .is_none_or(|latest| seq::is_newer(fh.frame_seq, latest))
        {
            self.latest_full_frame_seq = Some(fh.frame_seq);
        }

        self.evict_stale_frame_assemblies(now_us);

        // A frag_total of 0 is malformed (no valid fragment index can ever
        // satisfy frag_idx < frag_total); drop defensively.
        if frag_total == 0 {
            return;
        }
        // `frag_total` is an attacker-chosen u16 and sizes a Vec on first
        // sight; refuse claims no real access unit makes.
        if frag_total > MAX_FRAME_FRAGMENTS {
            return;
        }

        self.frame_assemblies
            .entry(fh.frame_seq)
            .or_insert_with(|| FrameAssembly {
                header: fh,
                created_us: now_us,
                fragments: vec![None; usize::from(frag_total)],
                received: 0,
                bytes: 0,
            });
        // A new IDR assembly supersedes the older ones: they go now, not at
        // the next datagram, so the map is never more than the window plus one.
        if fh.is_keyframe() {
            self.evict_stale_frame_assemblies(now_us);
        }
        let Some(asm) = self.frame_assemblies.get_mut(&fh.frame_seq) else {
            return;
        };

        let fi = usize::from(frag_idx);
        if fi < asm.fragments.len() && asm.fragments[fi].is_none() {
            // Bound the access unit itself, not only its fragment count: each
            // fragment can carry a full datagram. An oversize unit is
            // abandoned whole -- a truncated H.264 stream is undecodable.
            if asm.bytes + payload.len() > MAX_H264_ACCESS_UNIT_BYTES {
                self.frame_assemblies.remove(&fh.frame_seq);
                return;
            }
            asm.bytes += payload.len();
            asm.fragments[fi] = Some(payload.to_vec());
            asm.received += 1;
        }
        self.finish_frame_if_complete(fh.frame_seq, now_us, events);
    }

    /// The newest IDR assembly held, if any.
    fn newest_idr_assembly(&self) -> Option<u32> {
        self.frame_assemblies
            .iter()
            .filter(|(_, a)| a.header.is_keyframe())
            .map(|(&s, _)| s)
            .max_by(|a, b| seq::cmp(*a, *b))
    }

    /// Evict in-progress assemblies older than `latest - 2`, except the newest
    /// IDR assembly while it is inside its exemption: an older IDR is
    /// superseded by it, and exempting every one would let a stream of IDR
    /// fragments with fresh frame numbers (each claiming 16 K fragments) hold
    /// memory for the exemption's length.
    fn evict_stale_frame_assemblies(&mut self, now_us: u64) {
        let latest = self.latest_full_frame_seq;
        let keep = self.newest_idr_assembly().filter(|seq| {
            self.frame_assemblies
                .get(seq)
                .is_some_and(|a| now_us.saturating_sub(a.created_us) < IDR_EXEMPT_US)
        });
        self.frame_assemblies.retain(|&s, _| {
            !latest.is_some_and(|l| seq::older_than_window(s, l, 2)) || Some(s) == keep
        });
    }

    /// Whether a fragment older than the window may still be taken: it belongs
    /// to the newest IDR, which either has an assembly inside its exemption
    /// already, or is newer than any IDR assembly held and may start one.
    fn idr_fragment_is_exempt(&self, fh: &FrameDesc, now_us: u64) -> bool {
        if !fh.is_keyframe() {
            return false;
        }
        match self.frame_assemblies.get(&fh.frame_seq) {
            Some(asm) => {
                now_us.saturating_sub(asm.created_us) < IDR_EXEMPT_US
                    && self.newest_idr_assembly() == Some(fh.frame_seq)
            }
            None => self
                .newest_idr_assembly()
                .is_none_or(|newest| seq::is_newer(fh.frame_seq, newest)),
        }
    }

    fn finish_frame_if_complete(&mut self, frame_seq: u32, now_us: u64, events: &mut Vec<Event>) {
        let complete = self
            .frame_assemblies
            .get(&frame_seq)
            .is_some_and(|a| a.received == a.fragments.len());
        if complete {
            let asm = match self.frame_assemblies.remove(&frame_seq) {
                Some(a) => a,
                None => return,
            };
            // The gate decides. A frame it refuses is never
            // decoded, and is reported as refused in the next frame ack.
            let reset_decoder = match self.h264_gate.on_frame(&asm.header, now_us) {
                Verdict::Feed { reset_decoder } => reset_decoder,
                Verdict::Refuse(cause) => {
                    // A copy of a frame already fed is stale, not refused: the
                    // original has an answer coming, and a refusal now would
                    // race it.
                    let copy = cause == RefuseCause::Stale && self.h264_gate.was_fed(frame_seq);
                    if !copy {
                        self.frame_acks.record(frame_seq, false, now_us);
                    }
                    self.after_gate();
                    return;
                }
            };
            if reset_decoder {
                // Results from before the reset are untrustworthy only if the
                // decoder had failed. A reset on a healthy decoder (a GOP IDR)
                // leaves frames still in flight valid: their answers may
                // arrive after it.
                if self.decoder_broken {
                    self.decoder_epoch_start = Some(frame_seq);
                }
                self.decoder_broken = false;
            }
            self.after_gate();
            // The capture time if FRAME_INFO got here first; otherwise the
            // frame number, which is what a presentation timestamp is for.
            let timestamp_us = self
                .frame_captures
                .iter()
                .position(|&(s, _)| s == frame_seq)
                .and_then(|i| self.frame_captures.remove(i))
                .map_or(frame_seq, |(_, t)| t);
            let mut out = Vec::new();
            for b in asm.fragments.iter().flatten() {
                out.extend_from_slice(b);
            }
            self.note_trace_ready(asm.header.frame_seq, now_us, crate::trace::TraceCodec::H264);
            events.push(Event::NeedsH264 {
                frame_seq: asm.header.frame_seq,
                timestamp_us,
                is_keyframe: asm.header.is_keyframe(),
                ref_frame_seq: asm.header.ref_frame_seq,
                flags: asm.header.flags,
                slots: asm.header.slots,
                reset_decoder,
                payload: out,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    //! The assembly map's bound is `latest - 2`, in 32-bit serial order: what
    //! is held across the wrap (what no event can show).

    use crate::{ClientConfig, ClientCore, frame_one};
    use ghostframe_protocol::protocol::{FrameRefInfo, fragment_frame_ref};
    use ghostframe_protocol::seq;

    fn core() -> ClientCore {
        let mut core = ClientCore::new(
            ClientConfig {
                supports_h264: true,
                ..Default::default()
            },
            0,
        );
        while core.poll_transmit(0).is_some() {}
        core
    }

    fn two_fragments(seq: u32, idr: bool) -> Vec<Vec<u8>> {
        let info = if idr {
            FrameRefInfo::IDR
        } else {
            FrameRefInfo::predicted(seq::forward(seq, 1))
        };
        let dgs = fragment_frame_ref(seq, info, &[3u8; 20], 10).unwrap();
        assert_eq!(dgs.len(), 2);
        dgs
    }

    fn whole(core: &mut ClientCore, seq: u32) {
        let dgs = fragment_frame_ref(seq, FrameRefInfo::predicted(seq::forward(seq, 1)), &[1], 10)
            .unwrap();
        core.handle_datagram(&frame_one(&dgs[0]), 0);
    }

    #[test]
    fn an_incomplete_frame_before_the_wrap_is_evicted_once_the_stream_is_past_it() {
        let mut c = core();
        let a = two_fragments(0xFFFF_FFFE, false);
        c.handle_datagram(&frame_one(&a[0]), 0);
        assert!(c.frame_assemblies.contains_key(&0xFFFF_FFFE), "premise");
        // 0xFFFF_FFFF, 0, 1: A is 3 behind the newest.
        for s in [0xFFFF_FFFF, 0, 1] {
            whole(&mut c, s);
        }
        assert!(
            !c.frame_assemblies.contains_key(&0xFFFF_FFFE),
            "held: {:x?}",
            c.frame_assemblies.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_late_idr_newer_than_the_held_one_is_exempt_across_the_wrap() {
        let mut c = core();
        // An older IDR holds an assembly (inside its exemption).
        let held = two_fragments(0xFFFF_FFF0, true);
        c.handle_datagram(&frame_one(&held[0]), 0);
        // The stream is now past the wrap...
        whole(&mut c, 5);
        assert!(c.frame_assemblies.contains_key(&0xFFFF_FFF0), "premise");
        // ...and an IDR from before it, still newer than the held one though
        // the smaller number, starts late: outside the window, but it is the
        // newest IDR, so it is taken.
        let late = two_fragments(1, true);
        c.handle_datagram(&frame_one(&late[0]), 0);
        assert!(
            c.frame_assemblies.contains_key(&1),
            "the newest IDR is exempt from the window"
        );
        // Not exempt if it were older than the held one.
        let older = two_fragments(0xFFFF_FFE0, true);
        c.handle_datagram(&frame_one(&older[0]), 0);
        assert!(!c.frame_assemblies.contains_key(&0xFFFF_FFE0));
    }
}
