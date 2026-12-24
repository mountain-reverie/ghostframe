// SPDX-License-Identifier: MIT OR Apache-2.0
mod common;

use common::{connected_session, pump_with_wt};
use ghostframe_client_net::ClientNet;

/// The Hello queued by `ClientCore::new` at construction must survive the
/// gap between "queued" and "a feedback stream exists to carry it" — that
/// gap is exactly what `pending_stream_out` exists to bridge. Once the
/// WebTransport session is ready, `ClientNet` opens a bidi stream and
/// flushes it there; the server routes data on any bidi stream other than
/// the session stream into its feedback queue.
#[test]
fn hello_reaches_the_server_on_the_feedback_stream() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);

    let feedback = wt.drain_feedback();
    assert!(
        feedback.iter().any(|(_, m)| m.first() == Some(&0x01)),
        "server must receive the Hello message (type 0x01), got {feedback:?}"
    );
}

/// Input produced before the session is ready -- the pointer crossing the
/// window as it appears, the release of the Enter that launched the client --
/// must not reach the stream ahead of the Hello. The server reads the first
/// non-Hello message from a session that is not live yet as grounds to
/// discard the rest of that read, Hello included, and then closes the
/// connection at the HELLO deadline: a black window and no input, 20 s later
/// "no HELLO before deadline".
#[test]
fn input_sent_before_the_session_is_ready_does_not_precede_the_hello() {
    use common::{admitting_server, pinned_hash};
    use ghostframe_client_net::{ClientNet, ClientNetConfig};
    use ghostframe_lib::WebTransportServer;
    use std::net::{Ipv6Addr, SocketAddr};
    use std::time::Instant;

    let mut server = admitting_server();
    let mut wt = WebTransportServer::new();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        supports_h264: false,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    // A pointer move, as the CLI encodes it, before any handshake step.
    client.send_input(
        ghostframe_client_core::input::encode_pointer_move(0x10, 0x20, 0).to_vec(),
        now_us,
    );

    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 128);
    assert!(wt.is_connected(), "server must accept the CONNECT");

    let first: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .flat_map(|(_, d)| d)
        .collect();
    assert_eq!(
        first.first(),
        Some(&0x01),
        "the first byte on the feedback stream must be the Hello's type, got {first:02x?}"
    );
}

/// The control for the test above: input sent once the session is ready does
/// arrive, so dropping early input is not hiding input altogether.
#[test]
fn input_sent_after_the_session_is_ready_reaches_the_server() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let _ = wt.drain_feedback();

    let motion = ghostframe_client_core::input::encode_pointer_move(0x10, 0x20, 7).to_vec();
    client.send_input(motion.clone(), now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);

    let got: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .flat_map(|(_, d)| d)
        .collect();
    assert!(
        got.windows(motion.len()).any(|w| w == motion.as_slice()),
        "input after SessionReady must reach the server, got {got:02x?}"
    );
}

/// A reset request reaches the server on the feedback stream, byte for byte,
/// once the session is ready (and after the Hello).
#[test]
fn a_reset_request_reaches_the_server_on_the_feedback_stream() {
    use ghostframe_client_core::ResetReason;
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let _ = wt.drain_feedback();

    client.request_reset(ResetReason::DecoderFailure, 0x0102_0304, now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);

    let got: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .flat_map(|(_, d)| d)
        .collect();
    let want = [0x06, 0x05, 0x00, 0x01, 0x04, 0x03, 0x02, 0x01];
    assert!(
        got.windows(want.len()).any(|w| w == want),
        "reset request must reach the server, got {got:02x?}"
    );
}

/// A client that asks for H.264 sets CAP_H264 (0x01) in its HELLO.
#[test]
fn an_h264_client_advertises_both_h264_hello_bits() {
    use common::{admitting_server, pinned_hash};
    use ghostframe_client_net::{ClientNet, ClientNetConfig};
    use ghostframe_lib::WebTransportServer;
    use std::net::{Ipv6Addr, SocketAddr};
    use std::time::Instant;

    let mut server = admitting_server();
    let mut wt = WebTransportServer::new();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        supports_h264: true,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 128);

    let got: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .flat_map(|(_, d)| d)
        .collect();
    assert_eq!(
        &got[..4],
        &[0x01, 0x01, 0x00, 0x11],
        "HELLO, got {got:02x?}"
    );
}

use ghostframe_lib::StatsWrite;
use ghostframe_protocol::stats::{
    MetricDescriptor, MetricGroup, MetricKind, MetricValue, SERVER_MSG_STATS_SAMPLE,
    ServerFrameReader, StatsSample, StatsSchema,
};

/// Send a stats subscription on a fresh client return stream and pin that
/// stream on the raw `WebTransportServer`, as `IoBridge::apply_stats_subscribe`
/// does in production.
fn subscribe_stats_and_pin(
    client: &mut ClientNet,
    server: &mut ghostframe_lib::QuicServer,
    wt: &mut ghostframe_lib::WebTransportServer,
    base: std::time::Instant,
    now_us: &mut u64,
) -> quinn_proto::StreamId {
    client.set_stats_subscribed(true, *now_us);
    pump_with_wt(client, server, wt, base, now_us, 32);
    let mut sid = None;
    for (stream, bytes) in wt.drain_feedback() {
        if bytes.windows(4).any(|window| window == [0x07, 1, 0, 1]) {
            sid = Some(stream);
        }
    }
    let sid = sid.expect("stats subscribe reached the server on its return stream");
    assert!(
        wt.note_stats_subscribe_on(sid),
        "the subscription's own stream becomes the return stream"
    );
    sid
}

/// What the server writes on the return stream reaches the client's reader,
/// on the real quinn pair (the wire path of the stats stream).
#[test]
fn a_stats_frame_written_by_the_server_reaches_the_client() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let _ = wt.drain_feedback();
    let _return_sid = subscribe_stats_and_pin(&mut client, &mut server, &mut wt, base, &mut now_us);

    let schema = text_schema();
    let frame = StatsSample {
        schema_id: schema.schema_id,
        timestamp_us: 77,
        values: vec![MetricValue::Text("tile".into())],
    }
    .encode_frame();
    let conn = server.connections.values_mut().next().expect("connection");
    assert_eq!(wt.write_stats_frame(conn, &frame), StatsWrite::Written);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);

    let got = client.read_feedback_return(now_us);
    assert_eq!(got, frame, "the bytes arrive unchanged, on the return half");
    assert!(
        client.read_feedback_return(now_us).is_empty(),
        "a read drains: the same bytes are not returned twice"
    );
}

/// Base servers routed stats replies using the last feedback stream they
/// read, which can be the primary input-bearing stream even after a
/// subscription arrived on the dedicated return stream. Head ClientNet still
/// drains that return half so stats survive a server-only rollback.
#[test]
fn stats_written_on_the_primary_return_half_still_reach_the_client() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let primary_sid = wt
        .drain_feedback()
        .into_iter()
        .find(|(_, bytes)| bytes.first() == Some(&0x01))
        .map(|(sid, _)| sid)
        .expect("the primary stream carries the initial HELLO");
    client.set_stats_subscribed(true, now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let routed = wt.drain_feedback();
    assert!(
        routed
            .iter()
            .any(|(_, bytes)| bytes.windows(4).any(|w| w == [0x07, 1, 0, 1])),
        "premise: the subscription went out on the dedicated return stream"
    );
    assert!(
        wt.note_stats_subscribe_on(primary_sid),
        "simulate a base server pinning the primary stream"
    );

    let frame = text_schema().encode_frame();
    let conn = server.connections.values_mut().next().expect("connection");
    assert_eq!(wt.write_stats_frame(conn, &frame), StatsWrite::Written);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    assert_eq!(
        client.read_feedback_return(now_us),
        frame,
        "a server reply on the primary return half still reaches the parser"
    );
}

/// Opening the dedicated return stream replays HELLO before subscriptions.
/// If the client has already reported `NoDecoder`, that replay must not
/// re-advertise `CAP_H264` to the server.
#[test]
fn replaying_hello_after_no_decoder_does_not_readvertise_h264() {
    use common::{admitting_server, pinned_hash};
    use ghostframe_client_core::H264Outcome;
    use ghostframe_client_net::{ClientNet, ClientNetConfig};
    use ghostframe_lib::WebTransportServer;
    use ghostframe_protocol::feedback_stream::{CAP_H264, CAP_INPUT_ECHO, HELLO_MSG_TYPE};
    use std::net::{Ipv6Addr, SocketAddr};
    use std::time::Instant;

    let mut server = admitting_server();
    let mut wt = WebTransportServer::new();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        supports_h264: true,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 128);
    let initial: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .flat_map(|(_, bytes)| bytes)
        .collect();
    assert_eq!(
        &initial[..4],
        &[HELLO_MSG_TYPE, 1, 0, CAP_H264 | CAP_INPUT_ECHO],
        "premise: the initial HELLO advertises H.264"
    );

    client.h264_result(1, H264Outcome::NoDecoder, now_us);
    client.set_stats_subscribed(true, now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 64);
    let routed = wt.drain_feedback();
    let (_, replay) = routed
        .iter()
        .find(|(_, bytes)| bytes.windows(4).any(|w| w == [0x07, 1, 0, 1]))
        .expect("the return stream starts with HELLO then STATS_SUBSCRIBE");
    assert_eq!(
        &replay[..4],
        &[HELLO_MSG_TYPE, 1, 0, CAP_INPUT_ECHO],
        "the replayed HELLO preserves input echo but drops H.264 after NoDecoder"
    );
    assert_eq!(
        replay[3] & CAP_H264,
        0,
        "reopening diagnostics must not re-enable H.264"
    );
}

fn text_schema() -> StatsSchema {
    StatsSchema {
        schema_id: 1,
        server_version: "t".into(),
        host_name: "h".into(),
        metrics: vec![MetricDescriptor {
            id: 1,
            name: "n".into(),
            unit: "1".into(),
            kind: MetricKind::Text,
            group: MetricGroup::Other,
            label: "l".into(),
        }],
    }
}

/// With the client not reading, the stream's flow-control window fills. The
/// server must then refuse whole frames, never leave one torn: what the
/// client eventually reads decodes cleanly, in order, and contains exactly the
/// frames the server reported as written.
#[test]
fn a_full_window_refuses_whole_frames_and_never_tears_one() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let _ = wt.drain_feedback();
    let _return_sid = subscribe_stats_and_pin(&mut client, &mut server, &mut wt, base, &mut now_us);
    let schema = text_schema();

    let make = |i: u64| {
        StatsSample {
            schema_id: schema.schema_id,
            timestamp_us: i,
            values: vec![MetricValue::Text("x".repeat(200))],
        }
        .encode_frame()
    };

    let mut written: Vec<u64> = Vec::new();
    let mut blocked = false;
    for i in 0..200_000u64 {
        let conn = server.connections.values_mut().next().expect("connection");
        match wt.write_stats_frame(conn, &make(i)) {
            StatsWrite::Written => written.push(i),
            StatsWrite::Blocked => {
                blocked = true;
                break;
            }
            other => panic!("frame {i}: {other:?}"),
        }
    }
    assert!(
        blocked,
        "premise: 200k x ~205 bytes overruns quinn's 1.25 MB default stream window"
    );
    assert!(
        wt.stats_tail_len() > 0,
        "premise: the block left a held tail (a partial write), or this test tears nothing"
    );

    // The client drains; credit returns; the owed tail is flushed by the next
    // write, then one more frame goes after it.
    let mut reader = ServerFrameReader::default();
    let mut seen: Vec<u64> = Vec::new();
    let drain = |client: &mut ClientNet,
                 server: &mut _,
                 wt: &mut _,
                 now_us: &mut u64,
                 reader: &mut ServerFrameReader,
                 seen: &mut Vec<u64>| {
        for _ in 0..400 {
            pump_with_wt(client, server, wt, base, now_us, 8);
            reader.push(&client.read_feedback_return(*now_us));
            while let Some(f) = reader.next_frame() {
                let (ty, payload) = f.expect("no torn or oversize frame");
                assert_eq!(ty, SERVER_MSG_STATS_SAMPLE);
                let s = StatsSample::decode_payload(&payload, &text_schema())
                    .expect("every frame that arrives is whole");
                seen.push(s.timestamp_us);
            }
        }
    };
    drain(
        &mut client,
        &mut server,
        &mut wt,
        &mut now_us,
        &mut reader,
        &mut seen,
    );

    let last = u64::MAX;
    let conn = server.connections.values_mut().next().expect("connection");
    assert_eq!(
        wt.write_stats_frame(conn, &make(last)),
        StatsWrite::Written,
        "credit is back: the tail flushes and the new frame follows"
    );
    written.push(last);
    drain(
        &mut client,
        &mut server,
        &mut wt,
        &mut now_us,
        &mut reader,
        &mut seen,
    );

    assert_eq!(wt.stats_tail_len(), 0, "nothing is left owed");
    assert_eq!(reader.buffered(), 0, "no half frame is left in the reader");
    assert_eq!(
        seen, written,
        "exactly the frames reported Written, in order, none torn, none refused ones"
    );
}

/// A frame cut short by a full window must finish by itself once the window
/// opens, with no further `on` and no further frame: the service flushes held
/// tails every turn, subscribed or not. Without that, an `off` right after a
/// partial write leaves the client's reader mid-frame for good.
#[test]
fn a_held_tail_is_flushed_without_another_frame() {
    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let _ = wt.drain_feedback();
    let _return_sid = subscribe_stats_and_pin(&mut client, &mut server, &mut wt, base, &mut now_us);

    let frame = StatsSample {
        schema_id: 1,
        timestamp_us: 7,
        values: vec![MetricValue::Text("x".repeat(200))],
    }
    .encode_frame();
    for i in 0..200_000u64 {
        let conn = server.connections.values_mut().next().expect("connection");
        match wt.write_stats_frame(conn, &frame) {
            StatsWrite::Written => {}
            StatsWrite::Blocked => break,
            other => panic!("frame {i}: {other:?}"),
        }
        assert!(i < 199_999, "premise: the window fills");
    }
    let owed = wt.stats_tail_len();
    assert!(owed > 0, "premise: a partial write left a tail");

    // The panel unsubscribes here; the server writes no more frames. Only the
    // per-turn flush runs while the client drains.
    let mut reader = ServerFrameReader::default();
    for _ in 0..400 {
        pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 8);
        let conn = server.connections.values_mut().next().expect("connection");
        wt.flush_stats_tail(conn);
        reader.push(&client.read_feedback_return(now_us));
        while let Some(f) = reader.next_frame() {
            f.expect("no torn frame");
        }
    }
    assert_eq!(wt.stats_tail_len(), 0, "the tail was written");
    assert_eq!(reader.buffered(), 0, "the reader holds no half frame");
}

/// A block rebuilt from repair makes the core emit a
/// RECOVERED status record. It must reach the server on a *second*
/// client-opened bidi stream (not the feedback stream), whose first byte is
/// `STREAM_KIND_REPAIR_STATUS`. Driven through the real path: framed
/// datagrams from the server side, one source withheld.
#[test]
fn recovered_status_reaches_the_server_on_a_second_tagged_stream() {
    use common::{admitting_server, pinned_hash};
    use ghostframe_client_net::{ClientNet, ClientNetConfig};
    use ghostframe_lib::WebTransportServer;
    use ghostframe_protocol::fec::codec::encode_repairs;
    use ghostframe_protocol::fec::frame::{RepairFrame, SourceFrame, push_record};
    use ghostframe_protocol::stream::STREAM_KIND_REPAIR_STATUS;
    use std::net::{Ipv6Addr, SocketAddr};
    use std::time::Instant;

    assert_eq!(STREAM_KIND_REPAIR_STATUS, 0x02);
    let mut server = admitting_server();
    let mut wt = WebTransportServer::new();
    let cfg = ClientNetConfig {
        server_name: "localhost".into(),
        server_cert_sha256: pinned_hash(&server),
        supports_h264: false,
        display: None,
    };
    let base = Instant::now();
    let mut now_us = 0u64;
    let mut client = ClientNet::new(cfg, now_us).expect("ClientNet::new");
    client
        .connect(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 443), now_us)
        .expect("connect");
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 128);
    assert!(wt.is_connected(), "server must accept the CONNECT");
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);

    // Nothing to report yet: no second stream, only the Hello's stream.
    let before = wt.drain_feedback_routed();
    assert!(
        before.iter().all(|(_, status, _)| !status),
        "no repair-status bytes before any framed datagram, got {before:?}"
    );

    // One block, k = 2; source 0 is lost, source 1 and one repair arrive.
    let mut r0 = Vec::new();
    push_record(&mut r0, b"first record");
    let mut r1 = Vec::new();
    push_record(&mut r1, b"second record");
    let s0 = SourceFrame {
        t_adv: 0,
        last: false,
        bundle_seq: 10,
        block_id: 7,
        idx: 0,
        records: &r0,
    };
    let s1 = SourceFrame {
        t_adv: 0,
        last: true,
        bundle_seq: 11,
        block_id: 7,
        idx: 1,
        records: &r1,
    };
    let syms = [s0.coded_symbol(), s1.coded_symbol()];
    let refs: Vec<&[u8]> = syms.iter().map(|s| s.as_slice()).collect();
    let reps = encode_repairs(&refs, &[0]).expect("encode_repairs");
    let repair = RepairFrame {
        rtt_hint: 0,
        bundle_seq: 12,
        block_id: 7,
        k: 2,
        repair_idx: 0,
        payload: &reps[0],
    };
    {
        let conn = server.connections.values_mut().next().unwrap();
        wt.send_datagram(conn, &s1.encode()).expect("send source");
        wt.send_datagram(conn, &repair.encode())
            .expect("send repair");
    }
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 64);

    // The server consumes the stream-kind byte (0x02) and marks the stream: what it queues
    // is the status records themselves, first a RECOVERED (type 0x01).
    let got = wt.drain_feedback_routed();
    assert!(
        got.iter()
            .any(|(_, status, d)| *status && d.first() == Some(&0x01)),
        "a RECOVERED record on a tagged second stream must reach the server as status bytes, got {got:02x?}"
    );
}

/// A server reset of the stats/trace return stream (for example when an owner
/// loses trace access or local capture stops mid-record) must recover the
/// return feed on a fresh stream without touching the separate input stream:
/// queued input continues on its original stream, the parser resets, and both
/// active subscriptions are re-sent at message boundaries.
#[test]
fn a_reset_feedback_return_recovers_on_a_fresh_stream_and_resubscribes() {
    use ghostframe_lib::StatsWrite;
    use ghostframe_protocol::trace::{ServerTraceRecord, TraceRecordWire};

    let (mut client, mut server, mut wt, mut now_us, base) = connected_session();
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let primary_sid = wt
        .drain_feedback()
        .into_iter()
        .map(|(sid, _)| sid)
        .next()
        .expect("the Hello arrived on the primary feedback stream");
    let input_primary = ghostframe_client_core::input::encode_pointer_move(1, 2, 1).to_vec();

    client.set_stats_subscribed(true, now_us);
    client.set_trace_capture(true, now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let mut old_sid = None;
    for (sid, bytes) in wt.drain_feedback() {
        if bytes.windows(4).any(|w| w == [0x07, 1, 0, 1]) {
            old_sid = Some(sid);
        }
    }
    let old_sid = old_sid.expect("subscriptions travel on their own return stream");
    assert_ne!(
        old_sid, primary_sid,
        "subscriptions and returns do not share the input-bearing stream"
    );
    assert!(
        wt.note_stats_subscribe_on(old_sid),
        "server pins the subscription stream"
    );

    let record = ServerTraceRecord {
        frame_seq: 1,
        input_echo: 2,
        echo_source: 1,
        capture_us: 3,
        stages: [4, 5],
        ..Default::default()
    };
    let trace_frame = TraceRecordWire::from_record(&record).encode_frame();
    for i in 0..200_000usize {
        let conn = server.connections.values_mut().next().expect("connection");
        assert!(
            i < 199_999,
            "premise: a partial trace tail needs a full stream window"
        );
        match wt.write_trace_frame(conn, &trace_frame) {
            StatsWrite::Written => {}
            StatsWrite::Blocked => panic!("trace frame {i} was refused before a tail"),
            other => panic!("trace frame {i}: {other:?}"),
        }
        if wt.stats_tail_len() > 0 {
            break;
        }
    }
    assert!(wt.stats_tail_len() > 0, "premise: trace tail was held");
    let conn = server.connections.values_mut().next().expect("connection");
    assert!(
        wt.abort_trace_tail(conn),
        "trace abort resets only the return stream"
    );

    // Input sent around the revocation stays on the untouched primary stream.
    client.send_input(input_primary.clone(), now_us);

    // Deliver the reset; reading it must abandon only the return stream,
    // reopen a replacement, and queue fresh subscriptions.
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 64);
    assert!(
        client.read_feedback_return(now_us).is_empty(),
        "the reset stream's bytes are discarded before the parser resets"
    );
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 64);
    let routed = wt.drain_feedback();
    let input_on_primary: Vec<u8> = routed
        .iter()
        .filter(|(sid, _)| *sid == primary_sid)
        .flat_map(|(_, bytes)| bytes.iter().copied())
        .collect();
    assert!(
        input_on_primary
            .windows(input_primary.len())
            .any(|w| w == input_primary.as_slice()),
        "input keeps flowing on the original input stream: {input_on_primary:02x?}"
    );
    let new_sid = routed
        .iter()
        .map(|(sid, _)| *sid)
        .find(|sid| *sid != old_sid && *sid != primary_sid)
        .expect("a replacement return stream reaches the server");
    let resent: Vec<u8> = routed
        .into_iter()
        .filter(|(sid, _)| *sid == new_sid)
        .flat_map(|(_, bytes)| bytes)
        .collect();
    assert!(
        resent.windows(4).any(|w| w == [0x07, 1, 0, 1]),
        "ordinary stats subscription is re-sent: {resent:02x?}"
    );
    assert!(
        resent.windows(4).any(|w| w == [0x08, 1, 0, 1]),
        "trace subscription is re-sent: {resent:02x?}"
    );

    // The replacement return stream is usable for server frames again, and
    // later input still travels on the surviving primary stream.
    assert!(wt.note_stats_subscribe_on(new_sid));
    let schema_frame = text_schema().encode_frame();
    let conn = server.connections.values_mut().next().expect("connection");
    assert_eq!(
        wt.write_stats_frame(conn, &schema_frame),
        StatsWrite::Written,
        "the new return stream replaced the reset one"
    );
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    assert_eq!(
        client.read_feedback_return(now_us),
        schema_frame,
        "frames on the replacement stream reach the client"
    );
    let later_input = ghostframe_client_core::input::encode_pointer_move(3, 4, 2).to_vec();
    client.send_input(later_input.clone(), now_us);
    pump_with_wt(&mut client, &mut server, &mut wt, base, &mut now_us, 32);
    let later_on_primary: Vec<u8> = wt
        .drain_feedback()
        .into_iter()
        .filter(|(sid, _)| *sid == primary_sid)
        .flat_map(|(_, bytes)| bytes)
        .collect();
    assert!(
        later_on_primary
            .windows(later_input.len())
            .any(|w| w == later_input.as_slice()),
        "later input still uses the original input stream: {later_on_primary:02x?}"
    );
}
