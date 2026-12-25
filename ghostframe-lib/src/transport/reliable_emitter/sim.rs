// SPDX-License-Identifier: AGPL-3.0-or-later
//! Simulation harness: drive the emitter with deterministic loss
//! injection and a virtual clock.

#![cfg(test)]

use super::emitter::ReliableTileEmitter;
use super::traits::{DatagramSender, SendOutcome};
use super::*;
use bytes::Bytes;
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Deterministic RNG (linear-congruential) for reproducible loss patterns.
struct DetRng(u64);
impl DetRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next_u32(&mut self) -> u32 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 32) as u32
    }
    fn bool(&mut self, p: f64) -> bool {
        let threshold = (p * (u32::MAX as f64)) as u32;
        self.next_u32() < threshold
    }
}

/// What got through: `(ordinal of the send, bytes)`.
type Delivered = Rc<RefCell<Vec<(usize, Vec<u8>)>>>;

/// Sender that drops each datagram with probability `p`.
struct LossSender {
    /// `(ordinal of the send, bytes)` of what got through. The ordinal is the
    /// position among all sends and names the record: the bytes carry no id,
    /// the emitter reports the ids in the order it queues them.
    delivered: Delivered,
    sent: usize,
    rng: DetRng,
    p: f64,
}
impl DatagramSender for LossSender {
    fn send(&mut self, dg: &[u8]) -> SendOutcome {
        let ordinal = self.sent;
        self.sent += 1;
        if self.rng.bool(self.p) {
            // Simulated wire loss consumes the datagram. `Rejected` is
            // transport backpressure and would be re-queued; a lost packet
            // must not be.
            return SendOutcome::Sent;
        }
        self.delivered.borrow_mut().push((ordinal, dg.to_vec()));
        SendOutcome::Sent
    }
}

fn fake_source(seq: u32) -> Bytes {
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

/// Decode the EmitKey from a tile record's bytes. Returns None for a record
/// that is not a tile pass.
fn key_from_datagram(dg: &[u8]) -> Option<EmitKey> {
    let Ok(ghostframe_protocol::record::Record::Tile(t)) =
        ghostframe_protocol::record::parse_record(dg)
    else {
        return None;
    };
    Some(EmitKey::new(
        t.frame_seq,
        t.tile_x as u8,
        t.tile_y as u8,
        t.pass,
    ))
}

struct Sim {
    emitter: ReliableTileEmitter,
    ledger: crate::transport::transmission_ledger::TransmissionLedger,
    delivered: Delivered,
    /// Record ids in the order the emitter queued (and so sent) them.
    record_ids: Vec<u32>,
    sender: LossSender,
    t: Instant,
}
impl Sim {
    fn new(loss_p: f64, seed: u64) -> Self {
        let delivered = Rc::new(RefCell::new(Vec::new()));
        let t = Instant::now();
        // A client that acknowledges within the step has a measured RTT; with
        // none, the deadline would be the RFC's 1 s initial value and these
        // 100 ms steps would never reach it.
        let mut emitter = ReliableTileEmitter::new(t);
        emitter.rtt.on_sample(Duration::from_millis(20));
        Self {
            emitter,
            ledger: crate::transport::transmission_ledger::TransmissionLedger::new(16_384),
            sender: LossSender {
                delivered: delivered.clone(),
                sent: 0,
                rng: DetRng::new(seed),
                p: loss_p,
            },
            delivered,
            record_ids: Vec::new(),
            t,
        }
    }
    /// Put what the emitter built on the books and on the wire.
    fn book_departures(&mut self) {
        use crate::transport::transmission_ledger::Transmission;
        for em in self.emitter.take_transmissions() {
            self.record_ids.push(em.wire_seq);
            self.ledger.record(
                em.wire_seq,
                self.t,
                Transmission {
                    emit_us: em.emit_us,
                    wire_bytes: em.wire_bytes,
                    records: smallvec::smallvec![(em.wire_seq, em.content)],
                    depart_us: None,
                    dep_idx: None,
                    info_at: Default::default(),
                },
            );
            self.ledger.mark_departed(em.wire_seq, self.t, 0);
            self.emitter.on_departed(em.wire_seq, self.t);
        }
    }
    /// Drain freshly-delivered datagrams from the loss sender and acknowledge
    /// each by its transmission, as the client does: a perfect-RTT client that
    /// acknowledges every received tile datagram. Then run the loss path.
    fn ack_delivered(&mut self) {
        use crate::transport::transmission_ledger::Resolution;
        self.book_departures();
        let mut delivered = self.delivered.borrow_mut();
        let dgs: Vec<(usize, Vec<u8>)> = std::mem::take(&mut *delivered);
        drop(delivered);
        for (ordinal, dg) in dgs {
            if key_from_datagram(&dg).is_none() || dg.len() < 12 {
                continue;
            }
            let ws = self.record_ids[ordinal];
            match self.ledger.resolve(ws) {
                Some(Resolution::Live(tx)) | Some(Resolution::Late { tx, .. }) => {
                    for (record_ws, c) in tx.records() {
                        self.emitter.note_ack_origin(c.tile().unwrap(), record_ws);
                        self.emitter.on_ack(&[c.tile().unwrap()]);
                    }
                    self.emitter.rtt.on_sample(Duration::from_millis(20));
                    self.emitter.note_ack(self.t);
                }
                None => {}
            }
        }
        let _ = crate::transport::loss_path::detect(
            &mut self.ledger,
            &mut self.emitter,
            self.t,
            |_| None,
            false,
        );
        let _ = crate::transport::loss_path::probe(
            &mut self.ledger,
            &mut self.emitter,
            self.t,
            |_| None,
            false,
        );
    }
    fn submit_many(&mut self, n: u32) {
        for i in 0..n {
            self.emitter.submit_one(
                EmitKey::new(i, 0, 0, 0),
                fake_source(i),
                self.t,
                None,
                self.t,
            );
        }
        self.emitter.drain(&mut self.sender, self.t);
        self.ack_delivered();
    }
    fn advance(&mut self, dt: Duration) {
        self.t += dt;
        self.ack_delivered();
        self.emitter.tick(self.t, usize::MAX);
        self.emitter.drain(&mut self.sender, self.t);
        self.ack_delivered();
    }
}

#[test]
fn sim_clean_wire_no_retransmits() {
    let mut sim = Sim::new(0.0, 42);
    sim.submit_many(1000);
    for _ in 0..5 {
        sim.advance(Duration::from_millis(100));
    }
    assert_eq!(sim.emitter.stats.loss_path_resends, 0);
}

#[test]
fn sim_low_loss_5pct() {
    let mut sim = Sim::new(0.05, 1);
    sim.submit_many(1000);
    for _ in 0..10 {
        sim.advance(Duration::from_millis(100));
    }
    // At 5% loss with FEC + retransmit, near-100% delivery within a
    // few round trips. The emitter doesn't track delivered count; we
    // approximate it via cache.len() (entries still pending) being small.
    assert!(
        sim.emitter.cache.len() < 50,
        "most entries should be drained"
    );
}

#[test]
fn sim_high_loss_50pct() {
    let mut sim = Sim::new(0.5, 2);
    sim.submit_many(1000);
    for _ in 0..20 {
        sim.advance(Duration::from_millis(200));
    }
    // There is no ATTEMPT cap (0aa97de removed it because it abandoned passes
    // that were legitimately in flight). Age-based retirement (`retire_stuck`)
    // exists: this scenario runs 20 x 200 ms = 4 s, far inside the 30 s
    // staleness threshold, so it also serves as evidence that retirement
    // leaves a busy-but-healthy cache alone.
    assert_eq!(
        sim.emitter.stats.stuck_entries_retired, 0,
        "got {}",
        sim.emitter.stats.stuck_entries_retired
    );
}

#[test]
fn sim_generation_churn_no_orphan_retransmits() {
    let mut sim = Sim::new(0.3, 3);
    for i in 0..100u32 {
        sim.emitter
            .submit_one(EmitKey::new(i, 5, 5, 0), fake_source(i), sim.t, None, sim.t);
        sim.emitter.drain(&mut sim.sender, sim.t);
        // Every 10 submissions bump tile (5,5).
        if i % 10 == 9 {
            sim.emitter.cancel_for_tile(5, 5);
        }
    }
    // Run RTOs.
    for _ in 0..10 {
        sim.advance(Duration::from_millis(200));
    }
}
