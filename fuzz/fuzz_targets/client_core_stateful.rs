#![no_main]
// SPDX-License-Identifier: MIT OR Apache-2.0

//! A whole client: `ClientCore` driven through a sequence of operations.
//!
//! The stateless targets cover each parser alone. This one holds the state
//! that hostile input has to be tolerated *across*: FEC block tables, frame
//! assemblies, the palette shadow, generation counters, NACK debouncing, the
//! H.264 gate. Raw datagrams keep the malformed-input coverage; structured
//! ones are built with the real encoders, with fuzzer-chosen fields, so the
//! sequence gets past the FEC framing into the reassembly code.
//!
//! Checked after every operation: `poll_timeout` is `Some` and not in the
//! past of the last timeout the core was run to, frame assemblies stay within
//! the window the core documents, every datagram it queues classifies to a
//! known inbound kind, and every stream message is a TLV of a registered
//! feedback-stream type.

use arbitrary::Arbitrary;
use ghostframe_client_core::{
    ClientConfig, ClientCore, H264Outcome, PollOutput, ResetReason, TileDelivery,
};
use ghostframe_protocol::eviction::{build_eviction_record, EvictionReason};
use ghostframe_protocol::fec::codec::encode_repairs;
use ghostframe_protocol::fec::frame::{push_record, PlainFrame, RepairFrame, SourceFrame};
use ghostframe_protocol::feedback_stream::CLIENT_STREAM_TYPES;
use ghostframe_protocol::protocol::{
    classify_inbound, fragment_frame_ref, Codec, FrameRefInfo, InboundKind,
};
use ghostframe_protocol::record::{build_frame_dimensions_record, TileRecord, MAX_TILE_PASS};
use libfuzzer_sys::fuzz_target;

/// Caps that keep an execution around a thousand per second.
const MAX_OPS: usize = 256;
const MAX_DATAGRAM: usize = 2048;
/// Most frame assemblies the core may hold: the window it keeps
/// (`latest - 2 ..= latest`) plus the newest IDR it exempts.
const MAX_FRAME_ASSEMBLIES: usize = 4;

#[derive(Arbitrary, Debug)]
enum Record {
    Tile {
        frame_seq: u32,
        tile_x: u16,
        tile_y: u16,
        codec: u8,
        generation: u16,
        pass: u8,
        payload: Vec<u8>,
    },
    FrameRef {
        frame_seq: u32,
        flags: u8,
        slots: u8,
        ref_frame_seq: u32,
        payload: Vec<u8>,
        fragment: u16,
    },
    Dimensions {
        frame_seq: u32,
        width: u32,
        height: u32,
    },
    Eviction(u8),
    /// FRAME_INFO (kind 0x03) with arbitrary TLV fields: known ids at the
    /// wrong or a grown length, unknown ids, a repeated id.
    FrameInfo {
        frame_seq: u32,
        fields: Vec<(u8, Vec<u8>)>,
    },
    /// A record of a kind the receiver does not decode: reserved (0x06 to
    /// 0x08) or unassigned. It is skipped by its length and counted.
    Other {
        kind: u8,
        body: Vec<u8>,
    },
}

#[derive(Arbitrary, Debug)]
enum Op {
    /// Whatever bytes: malformed-input coverage.
    Datagram(Vec<u8>),
    /// A valid PLAIN frame holding encoder-built records.
    Plain {
        bundle_seq: u32,
        records: Vec<Record>,
    },
    /// A valid SOURCE frame, and optionally the REPAIR that protects it.
    Source {
        bundle_seq: u32,
        block_id: u16,
        idx: u8,
        last: bool,
        t_adv: u8,
        records: Vec<Record>,
        with_repair: bool,
    },
    ServerStream(Vec<u8>),
    Advance(u32),
    Timeout,
    PollTransmit,
    H264Result {
        frame_seq: u32,
        outcome: u8,
    },
    RequestReset {
        reason: u8,
        frame_seq: u32,
    },
    SetDisplayMode {
        width: u16,
        height: u16,
    },
}

#[derive(Arbitrary, Debug)]
struct Input {
    supports_h264: bool,
    payload_delivery: bool,
    cdf53_wire: bool,
    ops: Vec<Op>,
}

/// One record's wire bytes, from the real encoders.
fn encode_record(r: &Record) -> Vec<Vec<u8>> {
    match r {
        Record::Tile {
            frame_seq,
            tile_x,
            tile_y,
            codec,
            generation,
            pass,
            payload,
        } => {
            // Codec 0 is not a codec any more: the encoder is handed 1..=4.
            let codec = match codec % 4 {
                0 => Codec::H264,
                1 => Codec::PalRle,
                2 => Codec::Solid,
                _ => Codec::Cdf53,
            };
            // A payload over MAX_TILE_PAYLOAD is refused by the receiver; the
            // fuzzer still sends it, capped at what a record can hold here.
            let record = TileRecord {
                codec,
                repaint: false,
                pass: *pass & MAX_TILE_PASS,
                frame_seq: *frame_seq,
                tile_x: *tile_x,
                tile_y: *tile_y,
                generation: *generation,
                payload: &payload[..payload.len().min(1024)],
            };
            vec![record.encode()]
        }
        Record::FrameRef {
            frame_seq,
            flags,
            slots,
            ref_frame_seq,
            payload,
            fragment,
        } => {
            let info = FrameRefInfo {
                flags: *flags,
                slots: *slots,
                ref_frame_seq: *ref_frame_seq,
            };
            let size = 16 + usize::from(*fragment % 512);
            fragment_frame_ref(
                *frame_seq,
                info,
                &payload[..payload.len().min(4096)],
                size,
            )
            .unwrap_or_default()
        }
        Record::Dimensions {
            frame_seq,
            width,
            height,
        } => vec![build_frame_dimensions_record(
            *frame_seq,
            *width,
            *height,
        )],
        Record::Other { kind, body } => {
            // 0x06 to 0x08 are reserved; everything from 0x09 up is unassigned
            // (0x01 to 0x05 are the five kinds the receiver decodes).
            // `kind` is a byte: 0..=2 give the reserved kinds, the rest map onto
            // 0x09..=0xFF (247 values). 0x00 is invalid in every namespace
            // (record.rs), so it is not generated.
            let kind = match *kind {
                k @ 0..=2 => 0x06 + k,
                k => 0x09 + (k - 3) % 0xF7,
            };
            let mut r = vec![kind];
            r.extend_from_slice(&body[..body.len().min(64)]);
            vec![r]
        }
        Record::FrameInfo { frame_seq, fields } => {
            let mut r = vec![0x03];
            r.extend_from_slice(&frame_seq.to_le_bytes());
            for (id, value) in fields.iter().take(8) {
                let value = &value[..value.len().min(16)];
                r.push(*id);
                r.push(value.len() as u8);
                r.extend_from_slice(value);
            }
            vec![r]
        }
        Record::Eviction(b) => {
            vec![build_eviction_record(if *b == 0 {
                EvictionReason::DisplacedByNewSession
            } else {
                EvictionReason::Unknown(*b)
            })]
        }
    }
}

/// The records of a frame, as one `{len, bytes}` run.
fn pack(records: &[Record]) -> Vec<u8> {
    let mut out = Vec::new();
    for r in records.iter().take(8) {
        for dg in encode_record(r) {
            if out.len() + dg.len() + 2 <= MAX_DATAGRAM {
                push_record(&mut out, &dg);
            }
        }
    }
    out
}

/// What must hold after every operation.
fn check_state(core: &ClientCore, floor_us: u64) {
    assert!(
        core.assembly_stats().frame_assemblies <= MAX_FRAME_ASSEMBLIES,
        "{} frame assemblies held",
        core.assembly_stats().frame_assemblies
    );
    let t = core
        .poll_timeout()
        .expect("a client always has a next timer");
    assert!(
        t >= floor_us,
        "poll_timeout {t} is before the last timeout {floor_us}"
    );
}

/// Everything the core queued: each datagram classifies to a known inbound
/// kind, each stream message starts with a feedback-stream type byte.
fn check_outputs(core: &mut ClientCore, now_us: u64) {
    while let Some(out) = core.poll_transmit(now_us) {
        match out {
            PollOutput::Datagram(d) => {
                let kind = classify_inbound(&d);
                assert!(
                    !matches!(kind, InboundKind::Empty | InboundKind::Unknown),
                    "the client queued a datagram the server cannot classify: {d:02x?}"
                );
            }
            PollOutput::Stream(s) => {
                // A run of TLV messages, each of a registered type, that
                // ends exactly at the end of the output.
                let mut rest: &[u8] = &s;
                while !rest.is_empty() {
                    assert!(
                        rest.len() >= 3 && CLIENT_STREAM_TYPES.iter().any(|(t, _)| *t == rest[0]),
                        "stream output holds {:?}",
                        rest.first()
                    );
                    let len = usize::from(u16::from_le_bytes([rest[1], rest[2]]));
                    assert!(rest.len() >= 3 + len, "a message cut short");
                    rest = &rest[3 + len..];
                }
            }
            PollOutput::RepairStatus(_) => {}
        }
    }
}

fuzz_target!(|input: Input| {
    let mut now_us: u64 = 1_000_000;
    let mut floor_us: u64 = 0;
    let mut core = ClientCore::new(
        ClientConfig {
            supports_h264: input.supports_h264,
            tile_delivery: if input.payload_delivery {
                TileDelivery::Payload
            } else {
                TileDelivery::Decoded
            },
            cdf53_wire: input.cdf53_wire,
            display: None,
        },
        now_us,
    );

    for op in input.ops.iter().take(MAX_OPS) {
        match op {
            Op::Datagram(d) => {
                let _ = core.handle_datagram(&d[..d.len().min(MAX_DATAGRAM)], now_us);
            }
            Op::Plain {
                bundle_seq,
                records,
            } => {
                let body = pack(records);
                let dg = PlainFrame {
                    bundle_seq: *bundle_seq,
                    records: &body,
                }
                .encode();
                let _ = core.handle_datagram(&dg, now_us);
            }
            Op::Source {
                bundle_seq,
                block_id,
                idx,
                last,
                t_adv,
                records,
                with_repair,
            } => {
                let body = pack(records);
                let src = SourceFrame {
                    last: *last,
                    t_adv: t_adv & 0x07,
                    bundle_seq: *bundle_seq,
                    block_id: *block_id,
                    idx: *idx,
                    records: &body,
                };
                let _ = core.handle_datagram(&src.encode(), now_us);
                if *with_repair {
                    let sym = src.coded_symbol();
                    if let Ok(rows) = encode_repairs(&[&sym], &[0]) {
                        if let Some(payload) = rows.first() {
                            let rep = RepairFrame {
                                rtt_hint: 0,
                                bundle_seq: bundle_seq.wrapping_add(1),
                                block_id: *block_id,
                                k: 1,
                                repair_idx: 0,
                                payload,
                            };
                            let _ = core.handle_datagram(&rep.encode(), now_us);
                        }
                    }
                }
            }
            Op::ServerStream(s) => {
                core.handle_server_stream(&s[..s.len().min(MAX_DATAGRAM)], now_us);
            }
            Op::Advance(us) => now_us += u64::from(*us),
            Op::Timeout => {
                let _ = core.on_timeout(now_us);
                floor_us = now_us;
            }
            Op::PollTransmit => check_outputs(&mut core, now_us),
            Op::H264Result { frame_seq, outcome } => {
                let outcome = match outcome % 4 {
                    0 => H264Outcome::Decoded,
                    1 => H264Outcome::NotOutput,
                    2 => H264Outcome::DecodeError,
                    _ => H264Outcome::NoDecoder,
                };
                core.h264_result(*frame_seq, outcome, now_us);
            }
            Op::RequestReset { reason, frame_seq } => {
                let reason = ResetReason::from_u8(1 + reason % 4).expect("1..=4 are defined");
                core.request_reset(reason, *frame_seq);
            }
            Op::SetDisplayMode { width, height } => core.request_display_mode(*width, *height),
        }
        check_state(&core, floor_us);
    }
    check_outputs(&mut core, now_us);
});
