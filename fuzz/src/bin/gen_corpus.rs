// SPDX-License-Identifier: MIT OR Apache-2.0

//! Seeds `fuzz/corpus/<target>/seed-*` from the protocol and client-core
//! encoders, so a fuzzer starts from valid messages instead of rediscovering
//! the framing byte by byte. The corpus is not checked in; the nightly runs
//! this and restores its cached corpus on top.
//!
//! Every seed is decoded again before it is written, and the generator
//! panics when one does not parse: a wire change that leaves a seed behind
//! fails here, loudly, instead of quietly seeding the fuzzer with garbage.
//!
//! `cargo run --manifest-path fuzz/Cargo.toml --bin gen_corpus [dir]`
//! (default `fuzz/corpus`, relative to the current directory).

use std::fs;
use std::path::{Path, PathBuf};

use ghostframe_protocol::codec::pal_rle::{
    decode_pal_rle, encode_pal_rle_payload, encode_pal_rle_payload_indices_raw, PaletteEntry,
};
use ghostframe_protocol::fec::feedback::{
    BundleAck, BundleAckBatch, LossReport, RepairAsk, RepairRequest,
};
use ghostframe_protocol::fec::frame::{
    parse, push_record, Frame, PlainFrame, RepairFrame, SourceFrame,
};
use ghostframe_protocol::fec::repair_status::{DeclineReason, StatusReader, StatusRecord};
use ghostframe_protocol::feedback_stream::{
    ClientCapabilities, DecodeErrorMsg, DisplayInfoMsg, DisplayModeMsg, FeedbackMsg,
    FeedbackStreamReader, HelloMsg, InputEvent, InputMsg, Next, ResetReason, ResetRequest,
};
use ghostframe_protocol::protocol::{
    fragment_frame_ref, Codec, FrameAck, FrameRefInfo, TileNackEntry, TileNackEnvelope,
};
use ghostframe_protocol::frame_info::FrameInfo;
use ghostframe_protocol::record::{build_frame_dimensions_record, parse_record, Record, TileRecord};
use ghostframe_protocol::stats::{
    MetricDescriptor, MetricGroup, MetricKind, MetricValue, StatsSample, StatsSchema,
    StatsSubscribe,
};

struct Out {
    root: PathBuf,
    counts: std::collections::BTreeMap<&'static str, usize>,
}

impl Out {
    fn seed(&mut self, target: &'static str, bytes: &[u8]) {
        let dir = self.root.join(target);
        fs::create_dir_all(&dir).expect("create corpus dir");
        let n = self.counts.entry(target).or_default();
        fs::write(dir.join(format!("seed-{n:03}")), bytes).expect("write seed");
        *n += 1;
    }
}

fn main() {
    let root = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "fuzz/corpus".into());
    let mut out = Out {
        root: Path::new(&root).to_path_buf(),
        counts: Default::default(),
    };
    server_to_client(&mut out);
    client_to_server(&mut out);
    payloads(&mut out);
    stats(&mut out);
    for (target, n) in &out.counts {
        println!("{target}: {n} seeds");
    }
}

fn tile_datagrams() -> Vec<Vec<u8>> {
    let mut v = vec![TileRecord {
        codec: Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: 7,
        tile_x: 3,
        tile_y: 2,
        generation: 1,
        payload: &[1, 2, 3, 4],
    }
    .encode()];
    v.extend(fragment_frame_ref(9, FrameRefInfo::IDR, &[0u8; 3000], 1000).unwrap());
    v.push(build_frame_dimensions_record(1, 1920, 1080));
    // FRAME_INFO (kind 0x03): every field, then one with a grown capture_us and
    // an unknown field in front of the rest, which a reader must skip.
    let info = FrameInfo {
        frame_seq: 7,
        capture_us: Some(1000),
        input_echo: Some(500),
        stages: Some([10, 20]),
        echo_source: Some(1),
    };
    let mut rec = Vec::new();
    info.encode(&mut rec);
    match parse_record(&rec) {
        Ok(Record::FrameInfo { frame_seq, body }) => {
            assert_eq!(FrameInfo::parse(frame_seq, body), Ok(info))
        }
        _ => panic!("the FRAME_INFO seed did not parse"),
    }
    v.push(rec);
    v.push(vec![
        0x03, 7, 0, 0, 0, // kind, frame_seq
        0x7F, 2, 0xAA, 0xBB, // unknown field
        0x01, 6, 1, 0, 0, 0, 0xCC, 0xDD, // capture_us, grown by two bytes
        0x04, 1, 1, // echo_source
    ]);
    v
}

fn server_to_client(out: &mut Out) {
    let dgs = tile_datagrams();
    let mut body = Vec::new();
    for d in &dgs {
        push_record(&mut body, d);
    }
    let plain = PlainFrame {
        bundle_seq: 1,
        records: &body,
    }
    .encode();
    let source = SourceFrame {
        last: true,
        t_adv: 3,
        bundle_seq: 2,
        block_id: 5,
        idx: 0,
        records: &body,
    };
    let repair = RepairFrame {
        rtt_hint: 4,
        bundle_seq: 3,
        block_id: 5,
        k: 1,
        repair_idx: 0,
        payload: &source.coded_symbol(),
    };
    for wire in [plain, source.encode(), repair.encode()] {
        assert!(parse(&wire).is_ok(), "a frame seed no longer parses");
        out.seed("fec_frame", &wire);
        out.seed("handle_udp", &wire);
    }
    // The stateful target reads `arbitrary` structures, which any bytes are;
    // a raw frame at the front is the nearest thing to a seed.
    for d in &dgs {
        out.seed("client_core_stateful", d);
    }
    match parse(&source.encode()) {
        Ok(Frame::Source(f)) => assert_eq!(f.records, &body[..]),
        _ => panic!("source seed did not parse as a source"),
    }
}

fn client_to_server(out: &mut Out) {
    // Datagrams.
    let mut nack = Vec::new();
    TileNackEnvelope {
        entries: vec![TileNackEntry {
            frame_seq: 5,
            tile_x: 1,
            tile_y: 2,
            pass_idx: 0,
        }],
    }
    .encode(&mut nack);
    assert!(TileNackEnvelope::decode(&nack).is_ok());
    out.seed("server_inbound_datagram", &nack);

    let mut ack = Vec::new();
    FrameAck {
        newest_seq: 12,
        decoded_mask: 0xff,
        refused_mask: 0,
    }
    .encode(&mut ack);
    assert!(FrameAck::decode(&ack).is_ok());
    out.seed("server_inbound_datagram", &ack);

    let batch = BundleAckBatch {
        entries: vec![
            BundleAck {
                bundle_seq: 1,
                arrival_us: 20_000,
            },
            BundleAck {
                bundle_seq: 2,
                arrival_us: 21_000,
            },
        ],
    }
    .encode();
    assert!(BundleAckBatch::decode(&batch).is_ok());
    out.seed("server_inbound_datagram", &batch);

    let loss = LossReport {
        interval_ms: 250,
        received: 100,
        lost_pre_fec: 2,
        recovered: 2,
        ..Default::default()
    }
    .encode();
    assert!(LossReport::decode(&loss).is_ok());
    out.seed("server_inbound_datagram", &loss);

    let req = RepairRequest {
        entries: vec![RepairAsk {
            block_id: 4,
            have: 3,
            missing: 1,
            first_new_idx: 0,
        }],
    }
    .encode();
    assert!(RepairRequest::decode(&req).is_ok());
    out.seed("server_inbound_datagram", &req);

    // The feedback stream: a steering byte, the stream-kind byte, then messages.
    let mut stream = Vec::new();
    HelloMsg {
        caps: ClientCapabilities {
            supports_h264: true,
            input_echo: false,
        },
    }
    .encode(&mut stream);
    DisplayInfoMsg {
        max_width: 1920,
        max_height: 1080,
        scale_milli: 1000,
        mm_width: 500,
        mm_height: 300,
    }
    .encode(&mut stream);
    DisplayModeMsg {
        width: 1280,
        height: 720,
    }
    .encode(&mut stream);
    DecodeErrorMsg {
        codec: 2,
        tile_x: 4,
        tile_y: 5,
        error_code: 3,
    }
    .encode(&mut stream);
    ResetRequest {
        reason: ResetReason::GateReset,
        frame_seq: 77,
    }
    .encode(&mut stream);
    for event in [
        InputEvent::PointerButton {
            x: 10,
            y: -4,
            button: 1,
            down: true,
        },
        InputEvent::KeyDown { keysym: 0xff0d },
    ] {
        InputMsg {
            event,
            client_time_us: 123_456,
        }
        .encode(&mut stream);
    }
    StatsSubscribe { on: true }.encode(&mut stream);
    let mut reader = FeedbackStreamReader::new();
    reader.push(&stream);
    let mut read = 0;
    while let Next::Msg(m) = reader.next() {
        assert!(
            !matches!(
                m,
                FeedbackMsg::Unknown(_)
                    | FeedbackMsg::UnknownInputSubKind(_)
                    | FeedbackMsg::Malformed(_)
            ),
            "a seed message is skipped"
        );
        read += 1;
    }
    assert_eq!(read, 8, "the feedback-stream seed no longer reads back");
    for steer in [0u8, 1, 7] {
        // The stream is led by its kind byte, as on the wire.
        let mut seed = vec![steer, ghostframe_protocol::stream::STREAM_KIND_FEEDBACK];
        seed.extend_from_slice(&stream);
        out.seed("feedback_stream", &seed);
    }

    // The repair-status stream.
    let mut status = vec![ghostframe_protocol::stream::STREAM_KIND_REPAIR_STATUS];
    for r in [
        StatusRecord::Recovered(vec![1, 2, 3]),
        StatusRecord::ContentRejected(vec![(9, 1)]),
        StatusRecord::Declined {
            block_id: 6,
            reason: DeclineReason::Pruned,
            k: 4,
            missing: vec![0b0110],
        },
    ] {
        r.encode(&mut status);
    }
    // The tag byte opens the stream and is not a record; the reader the
    // server runs sees the bytes after it.
    let mut check = StatusReader::default();
    assert_eq!(
        check
            .push(&status[1..])
            .expect("status seed reads")
            .records
            .len(),
        3
    );
    for steer in [0u8, 1, 5] {
        let mut seed = vec![steer];
        seed.extend_from_slice(&status);
        out.seed("repair_status_stream", &seed);
    }
}

fn payloads(out: &mut Out) {
    let mut entry = PaletteEntry {
        count: 4,
        ..Default::default()
    };
    for (i, c) in entry.colors.iter_mut().enumerate() {
        *c = [i as u8 + 1, 0x10 + i as u8, 0x20 + i as u8, 0xFF];
    }
    let mut indices = [0u8; 512];
    for (i, b) in indices.iter_mut().enumerate() {
        *b = ((i as u8 % 4) << 4) | ((i as u8).wrapping_add(1) % 4);
    }
    // Target layout: generation, pass, the count of the palette the target's
    // cache holds (0: none), then the payload. Each seed is decoded as the
    // target slices it, so a layout slip fails here and not silently.
    for bundled in [true, false] {
        let payload = encode_pal_rle_payload(&indices, &entry, 9, bundled);
        let mut seed = vec![0, 0, if bundled { 0 } else { entry.count }];
        seed.extend_from_slice(&payload);
        let cached = (seed[2] != 0).then_some(&entry);
        assert!(
            decode_pal_rle(&seed[3..], cached).is_ok(),
            "a PalRle seed no longer decodes"
        );
        out.seed("decode_tile_payload", &seed);
    }
    let raw = encode_pal_rle_payload_indices_raw(&indices, 9);
    let mut seed = vec![0, 0, entry.count];
    seed.extend_from_slice(&raw);
    assert_eq!(seed[3], 0x02, "the indices_raw flag byte leads the payload");
    out.seed("decode_tile_payload", &seed);
    out.seed("decode_tile_payload", &[0, 0, 0, 10, 20, 30, 255]);
}

fn stats(out: &mut Out) {
    let schema = StatsSchema {
        schema_id: 3,
        server_version: "fuzz".into(),
        host_name: "host".into(),
        metrics: vec![
            MetricDescriptor {
                id: 1,
                name: "ghostframe.bwe.estimate".into(),
                unit: "bit/s".into(),
                kind: MetricKind::Gauge,
                group: MetricGroup::Bandwidth,
                label: "Estimate".into(),
            },
            MetricDescriptor {
                id: 2,
                name: "ghostframe.codec".into(),
                unit: "1".into(),
                kind: MetricKind::Text,
                group: MetricGroup::Video,
                label: "Codec".into(),
            },
        ],
    };
    let schema_wire = schema.encode_frame();
    let sample = StatsSample {
        schema_id: 3,
        timestamp_us: 123,
        values: vec![MetricValue::Num(2.5e6), MetricValue::Text("h264".into())],
    };
    let sample_wire = sample.encode_frame();
    let decoded = StatsSchema::decode_payload(&schema_wire[3..]).expect("schema seed");
    StatsSample::decode_payload(&sample_wire[3..], &decoded).expect("sample seed");

    // Target layout: u16 LE schema length, schema payload, sample payload.
    let mut seed = (schema_wire.len() as u16 - 3).to_le_bytes().to_vec();
    seed.extend_from_slice(&schema_wire[3..]);
    seed.extend_from_slice(&sample_wire[3..]);
    out.seed("stats_wire", &seed);
    out.seed("stats_wire", &schema_wire);
    out.seed("stats_wire", &sample_wire);
    let mut sub = Vec::new();
    StatsSubscribe { on: true }.encode(&mut sub);
    out.seed("stats_wire", &sub);
}
