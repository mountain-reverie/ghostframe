// SPDX-License-Identifier: AGPL-3.0-or-later
//! The emitter's knobs come from the config it is built with, not from the
//! process environment: two emitters in one process can differ.
//!

use super::pto::pto_for_attempt_with;
use super::{EmitKey, ReliableTileEmitter, RetxCause, RetxRequest};
use crate::config::{DiagnosticsConfig, EmitterConfig};
use bytes::Bytes;
use std::time::{Duration, Instant};

fn emitter(backoff_max: Duration, diag: &DiagnosticsConfig) -> ReliableTileEmitter {
    let cfg = EmitterConfig {
        rto_backoff_max: backoff_max,
    };
    let mut e = ReliableTileEmitter::with_config(Instant::now(), cfg, diag);
    e.rtt.on_sample(Duration::from_millis(100));
    e
}

fn tile_datagram(seq: u32) -> Bytes {
    ghostframe_protocol::record::TileRecord {
        codec: ghostframe_protocol::protocol::Codec::Solid,
        repaint: false,
        pass: 0,
        frame_seq: seq,
        tile_x: 0,
        tile_y: 0,
        generation: 0,
        payload: &[0u8; 11],
    }
    .encode()
    .into()
}

/// A 100 ms sample gives a 305 ms PTO; at five doublings that is 9.76 s, so
/// the ceiling is what each emitter reports. The two ceilings differ, so a
/// process-wide copy (the old `OnceLock`) could not have served both.
#[test]
fn two_emitters_with_different_backoff_ceilings_give_different_ptos() {
    let diag = DiagnosticsConfig::default();
    let short = emitter(Duration::from_secs(1), &diag);
    let long = emitter(Duration::from_secs(9), &diag);

    assert_eq!(short.pto_at(5), Duration::from_secs(1));
    assert_eq!(long.pto_at(5), Duration::from_secs(9));
    // Below both ceilings they agree: the knob changes only the cap.
    assert_eq!(short.pto_at(0), Duration::from_millis(305));
    assert_eq!(long.pto_at(0), Duration::from_millis(305));
    // The free function is the same arithmetic, with the config explicit.
    let explicit = EmitterConfig {
        rto_backoff_max: Duration::from_secs(1),
    };
    assert_eq!(
        pto_for_attempt_with(&explicit, &short.rtt, 5),
        short.pto_at(5)
    );
}

/// The probe timer's deadline uses the emitter's own ceiling too.
#[test]
fn the_probe_deadline_follows_the_emitters_ceiling() {
    let diag = DiagnosticsConfig::default();
    let t0 = Instant::now() + Duration::from_secs(60);
    let deadline_of = |max: Duration| {
        let mut e = emitter(max, &diag);
        // Three expiries: backoff exponent 3, 305 ms x 8 = 2.44 s uncapped.
        for i in 0..3 {
            e.rtt.on_pto_fire(t0 + Duration::from_secs(10 * i));
        }
        assert_eq!(e.rtt.pto_count(), 3, "premise: the backoff is engaged");
        let key = EmitKey::new(1, 0, 0, 0);
        e.submit_one(key, tile_datagram(1), t0, None, t0);
        let ws = e.take_transmissions()[0].wire_seq;
        e.on_departed(ws, t0);
        e.pto_deadline().expect("a departed pass arms the timer") - t0
    };
    let capped = deadline_of(Duration::from_millis(500));
    let uncapped = deadline_of(Duration::from_secs(9));
    assert_eq!(capped, Duration::from_millis(500));
    assert!(uncapped > capped, "{uncapped:?} must exceed {capped:?}");
}

/// `NO_RTO` reaches the emitter through the diagnostics it is built with, and
/// leaves the FEC hand-off alone.
#[test]
fn no_rto_comes_from_the_diagnostics_config() {
    let ask = |no_rto: bool, cause: RetxCause| {
        let diag = DiagnosticsConfig {
            no_rto,
            ..Default::default()
        };
        let mut e = emitter(Duration::from_secs(5), &diag);
        let t0 = Instant::now();
        let key = EmitKey::new(1, 0, 0, 0);
        e.submit_one(key, tile_datagram(1), t0, None, t0);
        let ws = e.take_transmissions()[0].wire_seq;
        e.request_retransmit(key, ws, cause)
    };
    assert_eq!(ask(true, RetxCause::Loss), RetxRequest::Disabled);
    assert_eq!(ask(true, RetxCause::Probe), RetxRequest::Disabled);
    assert_eq!(ask(true, RetxCause::Handoff), RetxRequest::Queued);
    // The control: the same pass, the knob off.
    assert_eq!(ask(false, RetxCause::Loss), RetxRequest::Queued);
}
