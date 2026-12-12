// SPDX-License-Identifier: MIT OR Apache-2.0
//! The session boundary. `app::client` drives this.
//!
//! Every export returns a value JS can inspect; none may `unwrap` on
//! wire-derived data. A panic here aborts the whole module — every later
//! call traps — so one malformed datagram would end the session rather than
//! drop a frame.

use ghostframe_client_core::{ClientConfig, ClientCore, TileDelivery};

/// Serialises `T` for JS, mapping serialisation failure to a `JsValue` error
/// rather than panicking.
#[cfg(target_arch = "wasm32")]
fn to_js<T: serde::Serialize>(value: &T) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue> {
    serde_wasm_bindgen::to_value(value).map_err(|e| wasm_bindgen::JsValue::from_str(&e.to_string()))
}

/// The browser's `ClientConfig`. `tile_delivery_payload = true` gives
/// validated, undecoded payloads for the GPU (`TileDelivery::Payload`); false
/// would route tiles down the native Decoded path and hand back RGBA, which
/// looks like it works and is wrong.
pub fn client_config(supports_h264: bool, tile_delivery_payload: bool) -> ClientConfig {
    ClientConfig {
        // The browser runs the same reference gate as the native client and
        // sends the H.264 feedback: frame acks and reset requests. HELLO
        // `CAP_H264` covers all of it.
        supports_h264,
        tile_delivery: if tile_delivery_payload {
            TileDelivery::Payload
        } else {
            TileDelivery::Decoded
        },
        cdf53_wire: false,
        display: None,
    }
}

/// The byte that opens the browser's feedback stream, written ahead of the
/// HELLO the core queued. It equals the HELLO's type byte (0x01), so a missing
/// or misplaced kind byte reads on the server as HELLO with len 256 and stalls
/// the session without a count: `the_feedback_stream_opens_with_its_kind_then_the_hello`
/// pins the order.
pub const FEEDBACK_STREAM_OPEN: [u8; 1] = [ghostframe_protocol::stream::STREAM_KIND_FEEDBACK];

/// A core for the browser, with this build's version for the stats panel.
pub fn new_client_core(config: ClientConfig, now_us: u64) -> ClientCore {
    let mut core = ClientCore::new(config, now_us);
    core.set_client_version(crate::CLIENT_VERSION);
    core
}

/// Feed a batch of datagrams (`concat` back to back, `lens[i]` the i-th
/// length, `arrivals_us[i]` its arrival) and return the events in arrival
/// order. Malformed batches are processed up to the first inconsistency.
/// The loop `handleDatagrams` always ran (see its doc for the batch format).
pub fn feed_datagrams(
    core: &mut ClientCore,
    concat: &[u8],
    lens: &[u32],
    arrivals_us: &[f64],
) -> Vec<ghostframe_client_core::Event> {
    let mut events = Vec::new();
    let mut offset = 0usize;
    for (len, at) in lens.iter().zip(arrivals_us.iter()) {
        let len = *len as usize;
        let Some(end) = offset.checked_add(len) else {
            break;
        };
        let Some(datagram) = concat.get(offset..end) else {
            break;
        };
        offset = end;
        // `as u64` saturates and maps NaN to 0, so a hostile or buggy
        // caller cannot wrap.
        events.extend(core.handle_datagram(datagram, *at as u64));
    }
    events
}

/// `cdf53Coverage`'s body, shared with the debug hooks.
#[cfg(target_arch = "wasm32")]
pub(crate) fn cdf53_coverage_js(
    core: &ClientCore,
) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue> {
    let s = core.cdf53_coverage_summary();
    to_js(&crate::boundary::WasmCdf53Coverage::from(&s))
}

/// `cdf53IncompleteTiles`'s body, shared with the debug hooks.
#[cfg(target_arch = "wasm32")]
pub(crate) fn cdf53_incomplete_js(
    core: &ClientCore,
    limit: usize,
) -> Result<wasm_bindgen::JsValue, wasm_bindgen::JsValue> {
    let v: Vec<crate::boundary::WasmCdf53IncompleteTile> = core
        .cdf53_incomplete_tiles(limit)
        .into_iter()
        .map(Into::into)
        .collect();
    to_js(&v)
}

/// `(tile, frame)` datagrams accepted, saturating into `u32` (a `u64` would
/// cross as a BigInt).
#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn datagram_counts(core: &ClientCore) -> (u32, u32) {
    let (tile, frame) = core.datagram_counts();
    (
        u32::try_from(tile).unwrap_or(u32::MAX),
        u32::try_from(frame).unwrap_or(u32::MAX),
    )
}

/// Core suites that lived in vitest and drove the wasm package through its JS
/// exports. They test `ClientCore` as the Rust client configures it
/// (`new_client_core(client_config(..), 0)`), so the browser config is under
/// test too.
#[cfg(test)]
mod moved_from_vitest {
    use super::*;
    use ghostframe_client_core::H264Outcome;
    use ghostframe_client_core::{Event, PollOutput, ResetReason, frame_one, frame_plain};
    use ghostframe_protocol::eviction::{EvictionReason, build_eviction_datagram};
    use ghostframe_protocol::fec::feedback::BundleAckBatch;
    use ghostframe_protocol::protocol::{
        Codec, NO_ACK, TILE_DATAGRAM_FLAG, TileFragmentInputs, build_frame_dimensions_datagram,
        fragment_tile,
    };

    fn core_with(h264: bool, payload: bool) -> ClientCore {
        new_client_core(client_config(h264, payload), 0)
    }

    fn tile(
        frame_seq: u32,
        tile_x: u8,
        tile_y: u8,
        codec: Codec,
        pass: u8,
        payload: &[u8],
        max_fragment: usize,
    ) -> Vec<Vec<u8>> {
        fragment_tile(
            &TileFragmentInputs {
                frame_seq: frame_seq | TILE_DATAGRAM_FLAG,
                tile_x,
                tile_y,
                codec,
                generation: 1,
                pass,
                timestamp_us: 0,
                repaint: false,
            },
            payload,
            max_fragment,
        )
        .unwrap()
    }

    fn drain(core: &mut ClientCore, now_us: u64) -> Vec<PollOutput> {
        let mut out = Vec::new();
        while let Some(o) = core.poll_transmit(now_us) {
            out.push(o);
        }
        out
    }

    /// One H.264 frame datagram: the 22-byte v2 header and `payload`.
    fn frame_datagram(
        frame_seq: u32,
        frag_idx: u16,
        frag_total: u16,
        wire_seq: u32,
        idr: bool,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&frame_seq.to_be_bytes());
        v.extend_from_slice(&frag_idx.to_be_bytes());
        v.extend_from_slice(&frag_total.to_be_bytes());
        v.extend_from_slice(&wire_seq.to_be_bytes());
        v.extend_from_slice(&0u32.to_be_bytes()); // timestamp_us
        v.push(u8::from(idr)); // flags
        v.push(0); // slots
        v.extend_from_slice(&(if idr { NO_ACK } else { 0 }).to_be_bytes()); // ref_frame_seq
        v.extend_from_slice(payload);
        v
    }

    // ---- datagram_batch.test.ts ----

    /// Five CDF 5/3 tiles of two passes each, reversed.
    fn scene() -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        // Pass 0: present_passes = 0b11, then three all-zero sign planes.
        let pass0 = [0, 0b11, 0, 1, 0xff, 0, 1, 0xff, 0, 1, 0xff];
        for t in 0..5u8 {
            let lit = 1 + t * 13;
            let mut payload = [0u8; 12];
            for ch in 0..3 {
                payload[ch * 4..ch * 4 + 4].copy_from_slice(&[0, 2, lit, 0xfe]);
            }
            out.extend(tile(1 + u32::from(t), t, 2, Codec::Cdf53, 0, &pass0, 1200));
            out.extend(tile(
                1 + u32::from(t),
                t,
                2,
                Codec::Cdf53,
                1,
                &payload,
                1200,
            ));
        }
        out.reverse();
        // Every datagram travels in a PLAIN frame of its own.
        out.iter()
            .enumerate()
            .map(|(i, d)| frame_plain(i as u32, &[d.as_slice()]))
            .collect()
    }

    fn concat(dgs: &[Vec<u8>]) -> (Vec<u8>, Vec<u32>) {
        (dgs.concat(), dgs.iter().map(|d| d.len() as u32).collect())
    }

    /// Replaces datagram_batch.test.ts "yields the same events as
    /// per-datagram handleDatagram".
    #[test]
    fn a_batch_yields_the_events_of_one_datagram_at_a_time() {
        let dgs = scene();
        let mut seq = core_with(false, false);
        let mut expected = Vec::new();
        for (i, d) in dgs.iter().enumerate() {
            expected.extend(seq.handle_datagram(d, 1000 + 3000 * i as u64));
        }
        // Non-vacuous: the scene must complete tiles.
        assert!(
            expected
                .iter()
                .any(|e| matches!(e, Event::TileReady { .. }))
        );
        let expected: Vec<String> = expected.iter().map(|e| format!("{e:?}")).collect();

        let mut batch = core_with(false, false);
        let (bytes, lens) = concat(&dgs);
        let arrivals: Vec<f64> = (0..dgs.len()).map(|i| 1000.0 + 3000.0 * i as f64).collect();
        let got = feed_datagrams(&mut batch, &bytes, &lens, &arrivals);
        let got: Vec<String> = got.iter().map(|e| format!("{e:?}")).collect();
        assert_eq!(got, expected);
        assert_eq!(datagram_counts(&batch), datagram_counts(&seq));
        // Arrivals are 3 ms apart, so the ACKs it queued carry different
        // millisecond stamps: one stamp for the whole batch would differ here.
        let a = drain_acks(&mut batch);
        let b = drain_acks(&mut seq);
        assert!(!a.is_empty());
        assert_eq!(a, b);
    }

    /// Every ack entry (bundle_seq, arrival_us) the core has queued
    /// by t = 1 s.
    fn drain_acks(core: &mut ClientCore) -> Vec<(u32, u32)> {
        core.on_timeout(1_000_000);
        let mut v = Vec::new();
        for o in drain(core, 1_000_000) {
            if let PollOutput::Datagram(b) = o
                && b[0] == ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE
            {
                let batch = BundleAckBatch::decode(&b).unwrap();
                v.extend(batch.entries.iter().map(|e| (e.bundle_seq, e.arrival_us)));
            }
        }
        v
    }

    /// Replaces datagram_batch.test.ts "tolerates length arrays that
    /// disagree with the buffer".
    #[test]
    fn a_lying_length_array_processes_the_consistent_prefix() {
        let dgs: Vec<Vec<u8>> = scene().into_iter().take(4).collect();
        let (bytes, lens) = concat(&dgs);
        // More length than exists in the last entry: the prefix is processed.
        let mut core = core_with(false, false);
        let mut lying = lens.clone();
        *lying.last_mut().unwrap() += 1000;
        feed_datagrams(&mut core, &bytes, &lying, &[0.0; 4]);
        assert_eq!(datagram_counts(&core), (dgs.len() as u32 - 1, 0));
        // Fewer arrival stamps than lengths: only the paired prefix.
        let mut core2 = core_with(false, false);
        feed_datagrams(&mut core2, &bytes, &lens, &[0.0; 2]);
        assert_eq!(datagram_counts(&core2), (2, 0));
        // NaN stamps neither wrap nor trap, and the datagrams are still fed.
        let mut core3 = core_with(false, false);
        feed_datagrams(&mut core3, &bytes, &lens, &[f64::NAN; 4]);
        assert_eq!(datagram_counts(&core3), (4, 0));
    }

    // ---- eviction.test.ts ----

    /// Replaces eviction.test.ts "surfaces as an Evicted event carrying the
    /// reason code".
    #[test]
    fn the_eviction_notice_is_one_evicted_event_with_its_reason() {
        let mut core = core_with(false, false);
        let dg = build_eviction_datagram(EvictionReason::DisplacedByNewSession);
        let events = core.handle_datagram(&frame_one(dg), 0);
        let evicted: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::Evicted { reason } => Some(*reason),
                _ => None,
            })
            .collect();
        assert_eq!(evicted, vec![EvictionReason::DisplacedByNewSession]);
        assert_eq!(evicted[0].to_byte(), 1);
    }

    /// Replaces eviction.test.ts "does not fire on an ordinary tile datagram".
    #[test]
    fn an_ordinary_tile_never_evicts() {
        let mut core = core_with(false, false);
        let frags = tile(7, 3, 4, Codec::Solid, 0, &[0; 4], 8);
        assert!(!frags.is_empty());
        for f in frags {
            assert!(
                !core
                    .handle_datagram(&frame_one(f), 0)
                    .iter()
                    .any(|e| matches!(e, Event::Evicted { .. }))
            );
        }
    }

    // ---- h264_ack.test.ts ----

    /// The bundle_seqs named by every acknowledgement batch queued by `now_us`.
    fn acked_bundle_seqs(core: &mut ClientCore, now_us: u64) -> Vec<u32> {
        core.on_timeout(now_us);
        let mut seqs = Vec::new();
        for o in drain(core, now_us) {
            if let PollOutput::Datagram(b) = o
                && b[0] == ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE
            {
                seqs.extend(
                    BundleAckBatch::decode(&b)
                        .unwrap()
                        .entries
                        .iter()
                        .map(|e| e.bundle_seq),
                );
            }
        }
        seqs.sort_unstable();
        seqs
    }

    /// Replaces h264_ack.test.ts "are acknowledged by wire_seq, and a NO_ACK
    /// fragment is not". Acknowledgements name the frame (`bundle_seq`) the
    /// fragment arrived in, so each fragment travels in a bundle whose
    /// number differs from its wire_seq.
    #[test]
    fn h264_fragments_are_acknowledged_by_the_bundle_they_arrived_in() {
        let mut core = core_with(true, true);
        drain(&mut core, 0); // the HELLO
        let dg = |bundle, d: Vec<u8>| frame_plain(bundle, &[d.as_slice()]);
        let mut events = core.handle_datagram(
            &dg(1041, frame_datagram(7, 0, 2, 41, true, &[1, 2, 3])),
            1_000,
        );
        events.extend(
            core.handle_datagram(&dg(1042, frame_datagram(7, 1, 2, 42, true, &[4, 5])), 2_000),
        );
        // Reassembled, so the datagrams were taken, not dropped.
        assert!(events.iter().any(|e| matches!(e, Event::NeedsH264 { .. })));
        // The bundle numbers differ from the records' wire_seqs (41, 42), so
        // an ACK that named the record instead of the bundle fails here.
        let acked = acked_bundle_seqs(&mut core, 20_000);
        assert_eq!(acked, vec![1041, 1042]);
        assert!(!acked.contains(&41) && !acked.contains(&42), "{acked:?}");
    }

    /// Replaces h264_ack.test.ts "a fragment older than the window is still
    /// acknowledged".
    #[test]
    fn a_fragment_older_than_the_window_is_still_acknowledged() {
        let mut core = core_with(true, true);
        drain(&mut core, 0);
        let dg = |bundle, d: Vec<u8>| frame_plain(bundle, &[d.as_slice()]);
        core.handle_datagram(&dg(1001, frame_datagram(50, 0, 1, 1, false, &[1])), 1_000);
        let stale =
            core.handle_datagram(&dg(1002, frame_datagram(10, 0, 1, 2, false, &[1])), 2_000);
        assert!(stale.is_empty());
        let acked = acked_bundle_seqs(&mut core, 20_000);
        assert_eq!(acked, vec![1001, 1002]);
        assert!(!acked.contains(&1) && !acked.contains(&2), "{acked:?}");
    }

    // ---- h264_result.test.ts (core half) ----

    #[derive(Debug, PartialEq)]
    struct FrameAck {
        newest: u32,
        decoded: u64,
        refused: u64,
    }

    struct Drained {
        acks: Vec<FrameAck>,
        resets: Vec<(u8, u32)>,
        order: Vec<u8>,
    }

    fn frame_acks(core: &mut ClientCore, now_us: u64) -> Drained {
        core.on_timeout(now_us);
        let mut d = Drained {
            acks: vec![],
            resets: vec![],
            order: vec![],
        };
        for o in drain(core, now_us) {
            match o {
                PollOutput::Datagram(b) => {
                    d.order.push(b[0]);
                    if b[0] == ghostframe_protocol::protocol::FRAME_ACK_ENVELOPE {
                        d.acks.push(FrameAck {
                            newest: u32::from_le_bytes(b[1..5].try_into().unwrap()),
                            decoded: u64::from_le_bytes(b[5..13].try_into().unwrap()),
                            refused: u64::from_le_bytes(b[13..21].try_into().unwrap()),
                        });
                    }
                }
                PollOutput::Stream(b) if b[0] == 0x06 => {
                    // RESET_REQUEST: [0x06][len 5][reason][frame_seq u32 LE]
                    d.resets
                        .push((b[3], u32::from_le_bytes(b[4..8].try_into().unwrap())));
                }
                PollOutput::Stream(_) | PollOutput::RepairStatus(_) => {}
            }
        }
        d
    }

    fn frame(seq: u32, idr: bool, reference: u32) -> Vec<u8> {
        let mut v = frame_datagram(seq, 0, 1, seq, idr, &[7, 7]);
        if !idr {
            v[18..22].copy_from_slice(&reference.to_be_bytes());
        }
        v
    }

    /// A browser core with its HELLO drained, returned alongside.
    fn h264_core() -> (ClientCore, Vec<PollOutput>) {
        let mut core = core_with(true, true);
        let hello = drain(&mut core, 0);
        (core, hello)
    }

    /// The HELLO of an H.264 browser is `[0x01][len 1][CAP_H264]`: one bit
    /// covers decoding and the acked-reference feedback, and no echo yet.
    #[test]
    fn the_hello_sets_cap_h264() {
        let (_, hello) = h264_core();
        let stream = hello
            .iter()
            .find_map(|o| match o {
                PollOutput::Stream(b) if b[0] == 0x01 => Some(b),
                _ => None,
            })
            .expect("a HELLO on the stream");
        assert_eq!(stream, &vec![0x01, 0x01, 0x00, 0x01]);
    }

    /// The first bytes the server reads on the browser's feedback stream:
    /// `[kind 0x01][HELLO type 0x01][len 1, u16 LE][caps]`. `app::client`
    /// writes `FEEDBACK_STREAM_OPEN` first, then the core's Stream outputs.
    #[test]
    fn the_feedback_stream_opens_with_its_kind_then_the_hello() {
        let (_, hello) = h264_core();
        let first = hello
            .iter()
            .find_map(|o| match o {
                PollOutput::Stream(b) => Some(b),
                _ => None,
            })
            .expect("the core queued a stream message at construction");
        let mut wire = FEEDBACK_STREAM_OPEN.to_vec();
        wire.extend_from_slice(first);
        assert_eq!(wire, vec![0x01, 0x01, 0x01, 0x00, 0x01]);
        // And the server's reader, fed these bytes after consuming the kind,
        // sees a HELLO, not a message of type 0x01 with len 256.
        let mut r = ghostframe_protocol::feedback_stream::FeedbackStreamReader::new();
        r.push(&wire[1..]);
        assert!(matches!(
            r.next(),
            ghostframe_protocol::feedback_stream::Next::Msg(
                ghostframe_protocol::feedback_stream::FeedbackMsg::Hello(_)
            )
        ));
    }

    /// Replaces h264_result.test.ts "acks a decoded frame, little-endian, and
    /// a refused one in the refused mask".
    #[test]
    fn acks_a_decoded_frame_and_a_refused_one_in_the_refused_mask() {
        let (mut core, _) = h264_core();
        let ev = core.handle_datagram(&frame_one(frame(1, true, 0)), 1_000);
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::NeedsH264 {
                reset_decoder: true,
                ..
            }
        )));
        assert!(frame_acks(&mut core, 1_000).acks.is_empty()); // fed, not yet decoded
        core.h264_result(1, H264Outcome::Decoded, 2_000);
        // The ack rides the ack batch: nothing due before it, then the batch
        // (0x01) and the frame ack (0x05) in one drain.
        assert!(frame_acks(&mut core, 2_000).order.is_empty());
        let first = frame_acks(&mut core, 6_000);
        assert_eq!(
            first.order,
            vec![
                ghostframe_protocol::fec::feedback::FEC_ACK_MSG_TYPE,
                ghostframe_protocol::protocol::FRAME_ACK_ENVELOPE
            ]
        );
        assert_eq!(
            first.acks,
            vec![FrameAck {
                newest: 1,
                decoded: 1,
                refused: 0
            }]
        );
        // Frame 2 never arrives; 3 names it: refused at the gate.
        let ev3 = core.handle_datagram(&frame_one(frame(3, false, 2)), 10_000);
        assert!(!ev3.iter().any(|e| matches!(e, Event::NeedsH264 { .. })));
        let d = frame_acks(&mut core, 16_000);
        assert_eq!(
            d.acks,
            vec![FrameAck {
                newest: 3,
                decoded: 0b100,
                refused: 0b001
            }]
        );
        assert_eq!(d.resets, vec![(4, 3)]); // GateReset, asked at once
    }

    /// Replaces h264_result.test.ts "turns a decode error into one paced
    /// decoder-failure request".
    #[test]
    fn a_decode_error_is_one_paced_decoder_failure_request() {
        let (mut core, _) = h264_core();
        core.handle_datagram(&frame_one(frame(1, true, 0)), 0);
        core.h264_result(1, H264Outcome::Decoded, 0);
        core.handle_datagram(&frame_one(frame(2, false, 1)), 1_000);
        core.h264_result(2, H264Outcome::DecodeError, 1_000);
        assert_eq!(frame_acks(&mut core, 1_000).resets, vec![(1, 2)]);
        core.h264_result(3, H264Outcome::DecodeError, 2_000);
        assert!(frame_acks(&mut core, 2_000).resets.is_empty());
    }

    /// Replaces h264_result.test.ts "counts access units that came out with
    /// no picture of their own".
    #[test]
    fn counts_access_units_with_no_picture_of_their_own() {
        let (mut core, _) = h264_core();
        core.handle_datagram(&frame_one(frame(1, true, 0)), 0);
        core.h264_result(1, H264Outcome::NotOutput, 0);
        core.handle_datagram(&frame_one(frame(2, false, 1)), 1_000);
        core.h264_result(2, H264Outcome::NotOutput, 1_000);
        assert_eq!(core.h264_not_output_stats(), (2, 2));
        core.handle_datagram(&frame_one(frame(3, false, 2)), 2_000);
        core.h264_result(3, H264Outcome::Decoded, 2_000);
        assert_eq!(core.h264_not_output_stats(), (2, 0));
    }

    /// Replaces h264_result.test.ts "ignores an outcome it does not know",
    /// and reset_request.test.ts "queues a 0x09 decoder-failure request on
    /// the stream" and "ignores a reason it does not know": the u8 mapping
    /// the wasm export had is gone with the export, so these now check what
    /// the core does with the typed values.
    #[test]
    fn h264_result_decoded_yields_a_frame_ack() {
        // Non-vacuous precondition: the same session, a known outcome, must
        // produce a frame ack.
        let (mut core, _) = h264_core();
        core.handle_datagram(&frame_one(frame(1, true, 0)), 0);
        core.h264_result(1, H264Outcome::Decoded, 0);
        assert!(!frame_acks(&mut core, 20_000).acks.is_empty());
    }

    /// Replaces reset_request.test.ts "queues a decoder-failure RESET_REQUEST
    /// on the stream".
    #[test]
    fn request_reset_queues_a_decoder_failure() {
        let (mut core, _) = h264_core();
        core.request_reset(ResetReason::DecoderFailure, 0x0102_0304);
        let out = core.poll_transmit(0);
        match out {
            Some(PollOutput::Stream(b)) => {
                assert_eq!(b[0], 0x06);
                assert_eq!(&b[1..3], &[5, 0]); // len 5
                assert_eq!(b[3], 1); // ResetReason::DecoderFailure
                assert_eq!(&b[4..8], &[4, 3, 2, 1]); // little-endian
            }
            other => panic!("expected a stream message, got {other:?}"),
        }
    }

    // ---- tile_assembly.test.ts ----

    /// A valid CDF 5/3 pass body: three channels of `[len=2][literal][zero
    /// run]`, each with its own literal.
    fn channels(lits: [u8; 3]) -> Vec<u8> {
        let mut p = vec![0u8; 12];
        for (ch, lit) in lits.iter().enumerate() {
            p[ch * 4..ch * 4 + 4].copy_from_slice(&[0, 2, *lit, 0xfe]);
        }
        p
    }

    /// The 384 bit-plane bytes the core hands up for `channels(lits)`.
    fn planes(lits: [u8; 3]) -> Vec<u8> {
        let mut out = vec![0u8; 384];
        for (ch, lit) in lits.iter().enumerate() {
            out[ch * 128] = *lit;
        }
        out
    }

    /// `(frame_seq, tile_x, tile_y, pass_idx, bit_planes)` of each completed
    /// tile in the events.
    fn payload_events(core: &mut ClientCore, dg: &[u8]) -> Vec<(u32, u8, u8, u8, Vec<u8>)> {
        core.handle_datagram(&frame_one(dg), 0)
            .into_iter()
            .filter_map(|e| match e {
                Event::TilePayload {
                    frame_seq,
                    tile_x,
                    tile_y,
                    data:
                        ghostframe_client_core::TileData::Cdf53 {
                            pass_idx,
                            bit_planes,
                            ..
                        },
                    ..
                } => Some((frame_seq, tile_x, tile_y, pass_idx, bit_planes)),
                _ => None,
            })
            .collect()
    }

    /// Replaces tile_assembly.test.ts "a tile pass completes from its single
    /// datagram".
    #[test]
    fn a_tile_pass_completes_from_its_single_datagram() {
        let mut core = core_with(false, true);
        let lits = [0x05, 0x06, 0x07];
        let frags = tile(7, 3, 4, Codec::Cdf53, 9, &channels(lits), 1200);
        assert_eq!(frags.len(), 1);
        assert_eq!(
            payload_events(&mut core, &frags[0]),
            vec![(7, 3, 4, 9, planes(lits))]
        );
    }

    /// Replaces tile_assembly.test.ts "a tile split over several datagrams is
    /// refused, whatever order it arrives in".
    #[test]
    fn a_tile_split_over_several_datagrams_is_refused() {
        let mut core = core_with(false, true);
        let frags = tile(7, 3, 4, Codec::Cdf53, 9, &channels([1, 2, 3]), 8);
        assert_eq!(frags.len(), 2);
        for f in frags.iter().rev() {
            assert!(payload_events(&mut core, f).is_empty());
        }
    }

    /// Replaces tile_assembly.test.ts "passes, frames and tiles keep their
    /// own identity in the event".
    #[test]
    fn passes_frames_and_tiles_keep_their_own_identity_in_the_event() {
        let mut core = core_with(false, true);
        let cases: [(u32, u8, u8, u8, [u8; 3]); 4] = [
            (0x1234, 10, 30, 0, [0x01, 0x02, 0x03]),
            (0x1234, 10, 30, 1, [0x40, 0x41, 0x42]),
            (100, 2, 3, 4, [0x11, 0x12, 0x13]),
            (101, 2, 3, 4, [0x44, 0x45, 0x46]),
        ];
        for (seq, tx, ty, pass, lits) in cases {
            let body = if pass == 0 {
                [vec![0x00, 0x03], channels(lits)].concat()
            } else {
                channels(lits)
            };
            let frags = tile(seq, tx, ty, Codec::Cdf53, pass, &body, 1200);
            assert_eq!(
                payload_events(&mut core, &frags[0]),
                vec![(seq, tx, ty, pass, planes(lits))]
            );
        }
    }

    /// Frame dimensions still arrive as one event (the builder the
    /// TypeScript suites could not call).
    #[test]
    fn frame_dimensions_arrive_as_an_event() {
        let mut core = core_with(false, true);
        let dg = build_frame_dimensions_datagram(1, 0, 640, 480);
        let ev = core.handle_datagram(&frame_one(dg), 0);
        assert!(ev.iter().any(|e| matches!(
            e,
            Event::FrameDimensions {
                width: 640,
                height: 480
            }
        )));
    }
}
