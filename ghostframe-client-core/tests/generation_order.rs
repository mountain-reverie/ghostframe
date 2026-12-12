// SPDX-License-Identifier: MIT OR Apache-2.0
//! Ordering of CDF 5/3 generations by the datagram's `frame_seq`, not by the
//! generation.
//!
//! The generation (16 bits) wraps and its "newer" test only separates
//! generations less than 2^15 apart. A pass far enough behind used to read
//! as *newer*: the client rewound the tile to that old generation, then
//! dropped every pass of the real current one as stale, leaving the
//! tile on old content. These tests drive `ClientCore::handle_datagram` so
//! both consumers of the rule (coverage bookkeeping and the integrator gate in
//! `reassembly`) are covered.
//!
//! The server labels every datagram of a tile generation with the `frame_seq`
//! of that generation's first datagram, so a generation's label is fixed and
//! later generations carry larger ones. Fixtures follow that.

use ghostframe_client_core::{
    ClientConfig, ClientCore, Event, PollOutput, TileDelivery, frame_plain,
};
use ghostframe_protocol::codec::cdf53;
use ghostframe_protocol::fec::feedback::BundleAckBatch;
use ghostframe_protocol::protocol::Codec;
use ghostframe_protocol::record::TileRecord;
use proptest::prelude::*;

const TILE_X: u16 = 2;
const TILE_Y: u16 = 1;

fn core() -> ClientCore {
    let mut c = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            tile_delivery: TileDelivery::Decoded,
            cdf53_wire: false,
            display: None,
        },
        0,
    );
    while c.poll_transmit(0).is_some() {}
    c
}

fn probe_core() -> ClientCore {
    let mut c = ClientCore::new(
        ClientConfig {
            supports_h264: true,
            tile_delivery: TileDelivery::Payload,
            cdf53_wire: false,
            display: None,
        },
        0,
    );
    while c.poll_transmit(0).is_some() {}
    c
}

fn tile_bytes(salt: u32) -> Vec<u8> {
    (0..4096)
        .map(|i| ((i as u32 * 7 + salt * 31) % 251) as u8)
        .collect()
}

/// One generation of the tile: its 14 pass payloads, generation and label.
#[derive(Clone)]
struct Generation {
    generation: u16,
    label: u32,
    payloads: Vec<Vec<u8>>,
    /// The passes on the wire. All 14 for `generation`; for
    /// `sparse_generation`, only those the content needs, as the server
    /// sends them (the others have an empty payload here).
    sent: Vec<u8>,
    /// Every pass in full, for the model render.
    dense: Vec<Vec<u8>>,
}

fn generation(generation: u16, label: u32, salt: u32) -> Generation {
    Generation {
        generation,
        label,
        payloads: cdf53::encode_passes(&cdf53::forward(&tile_bytes(salt))),
        sent: (0..14).collect(),
        dense: cdf53::encode_passes(&cdf53::forward(&tile_bytes(salt))),
    }
}

/// A flat tile, sent the way the server sends one: only the passes that
/// carry data, so a tile that held other content has planes at the absent
/// indices that only a generation reset clears.
fn sparse_generation(generation: u16, label: u32, level: u8) -> Generation {
    let coefficients = cdf53::forward(&vec![level; 4096]);
    let (_, sent_passes) = cdf53::encode_passes_sparse(&coefficients);
    let mut payloads = vec![Vec::new(); 14];
    let mut sent = Vec::new();
    for (idx, payload) in sent_passes {
        payloads[idx as usize] = payload;
        sent.push(idx);
    }
    Generation {
        generation,
        label,
        payloads,
        sent,
        dense: cdf53::encode_passes(&coefficients),
    }
}

/// The wire bytes of pass `pass` of `g`, carrying transmission id `wire_seq`.
fn datagram(g: &Generation, pass: u8, wire_seq: u32) -> Vec<u8> {
    raw_datagram(
        (TILE_X, TILE_Y),
        Codec::Cdf53,
        g.generation,
        g.label,
        pass,
        &g.payloads[pass as usize],
        wire_seq,
    )
}

fn raw_datagram(
    tile: (u16, u16),
    codec: Codec,
    generation: u16,
    label: u32,
    pass: u8,
    payload: &[u8],
    wire_seq: u32,
) -> Vec<u8> {
    let frags = vec![
        TileRecord {
            codec,
            repaint: false,
            pass,
            frame_seq: label,
            tile_x: tile.0,
            tile_y: tile.1,
            generation,
            payload,
        }
        .encode(),
    ];
    assert_eq!(frags.len(), 1, "one datagram per pass");
    let _ = wire_seq; // the record id is server-internal and no longer on the wire
    frags.into_iter().next().unwrap()
}

fn model_render(g: &Generation) -> Vec<u8> {
    let refs: Vec<&[u8]> = g.dense.iter().map(|p| p.as_slice()).collect();
    let bgr = cdf53::inverse(&cdf53::decode_passes(&refs));
    let mut rgba = vec![255u8; 4096];
    for px in 0..1024 {
        rgba[px * 4] = bgr[px * 3 + 2];
        rgba[px * 4 + 1] = bgr[px * 3 + 1];
        rgba[px * 4 + 2] = bgr[px * 3];
    }
    rgba
}

/// What one delivered datagram did.
struct Effect {
    /// The pass reached the integrator. Observed as a `TilePayload` from a
    /// second core fed the same datagrams in `Payload` mode: a stale pass is
    /// dropped before integration and produces none, an accepted one does.
    /// (Not as a `TileReady`: a pass that does not change the picture -- pass
    /// 0 alone, a duplicate -- draws nothing. Not as an ACK: the bundle that
    /// carried a stale pass is acknowledged all the same, it arrived.)
    accepted: bool,
    /// Pixels of the `TileReady` it produced, if it drew anything.
    rgba: Option<Vec<u8>>,
}

struct Rig {
    core: ClientCore,
    /// Sees the same datagrams in `Payload` mode, to tell acceptance.
    probe: ClientCore,
    now_us: u64,
    next_wire_seq: u32,
}

impl Rig {
    fn new() -> Self {
        Self {
            core: core(),
            probe: probe_core(),
            now_us: 0,
            next_wire_seq: 1000,
        }
    }

    /// Deliver pass `pass` of `g` in a bundle of its own and report whether it
    /// was accepted and whether its bundle was acknowledged.
    fn deliver(&mut self, g: &Generation, pass: u8) -> (Effect, bool) {
        let wire_seq = self.next_wire_seq;
        self.next_wire_seq += 1;
        self.deliver_bytes(datagram(g, pass, wire_seq), wire_seq)
    }

    /// Deliver an already-built datagram in the PLAIN bundle `wire_seq`.
    fn deliver_bytes(&mut self, bytes: Vec<u8>, wire_seq: u32) -> (Effect, bool) {
        self.now_us += 1000;
        let frame = frame_plain(wire_seq, &[&bytes]);
        let events = self.core.handle_datagram(&frame, self.now_us);
        let payloads = self.probe.handle_datagram(&frame, self.now_us);
        let mut effect = Effect {
            accepted: false,
            rgba: None,
        };
        for ev in events {
            if let Event::TileReady {
                tile_x,
                tile_y,
                rgba,
                ..
            } = ev
                && (tile_x, tile_y) == (TILE_X, TILE_Y)
            {
                effect.rgba = Some(rgba);
            }
        }
        effect.accepted = payloads.iter().any(|ev| {
            matches!(ev, Event::TilePayload { tile_x, tile_y, .. }
                if (*tile_x, *tile_y) == (TILE_X, TILE_Y))
        });
        // Flush the ACK batcher and look for this bundle.
        self.now_us += 100_000;
        let _ = self.core.on_timeout(self.now_us);
        let mut acked = false;
        while let Some(out) = self.core.poll_transmit(self.now_us) {
            if let PollOutput::Datagram(dg) = out
                && let Ok(batch) = BundleAckBatch::decode(&dg)
            {
                acked |= batch.entries.iter().any(|e| e.bundle_seq == wire_seq);
            }
        }
        // The probe core is never polled: only this one answers.
        (effect, acked)
    }
}

/// The wrap through the real datagram path (`handle_datagram`), same label:
/// 0x0000 follows 0xFFFF and renders; a later 0xFFFE is stale.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn generation_wrap_keeps_newer_through_the_datagram_path() {
    let before = generation(0xFFFF, 100, 3);
    let after = generation(0x0000, 100, 9);
    let behind = generation(0xFFFE, 100, 11);
    let mut rig = Rig::new();
    deliver_all(&mut rig, &before, 0..14);
    let last = deliver_all(&mut rig, &after, 0..14);
    assert_eq!(last.unwrap(), model_render(&after), "0x0000 renders");
    let (e, acked) = rig.deliver(&behind, 0);
    assert!(!e.accepted, "0xFFFE after 0x0000 must not be accepted");
    assert!(acked, "but its bundle arrived");
}

/// A pass `k` generations old, for the `k` a 4-bit compare got wrong
/// (9..=15) and for those it got right, arriving after the current
/// generation began. The current generation's passes must all still land.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn a_late_pass_of_an_old_generation_does_not_replace_the_current_one() {
    for k in 1u16..=15 {
        let old = generation(0, 10, 3);
        let cur = generation(k, 10 + u32::from(k), 9);
        let mut rig = Rig::new();

        // The old generation is held, then the current one starts.
        for p in 0..3 {
            let (e, acked) = rig.deliver(&old, p);
            assert!(e.accepted && acked, "k={k}: old gen pass {p} first arrival");
        }
        for p in 0..4 {
            let (e, acked) = rig.deliver(&cur, p);
            assert!(e.accepted && acked, "k={k}: current gen pass {p}");
        }
        // The late old pass.
        let (e, acked) = rig.deliver(&old, 12);
        assert!(
            !e.accepted,
            "k={k}: a {k}-generations-old pass was accepted"
        );
        assert!(
            acked,
            "k={k}: the bundle of a stale pass is still acknowledged"
        );
        // Everything else of the current generation must still be accepted
        // and acknowledged, and render the current content.
        let mut last = None;
        for p in 4..14 {
            let (e, acked) = rig.deliver(&cur, p);
            assert!(
                e.accepted && acked,
                "k={k}: current gen pass {p} dropped after a late old pass \
                 (accepted={}, acked={acked})",
                e.accepted
            );
            last = e.rgba.or(last);
        }
        assert_eq!(last.unwrap(), model_render(&cur), "k={k}: wrong content");
    }
}

/// A retransmission of the current generation -- same label, a later
/// transmission -- is accepted and acknowledged, even after the generation's
/// other passes and after a late pass of an older one.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn a_retransmission_of_the_current_generation_is_accepted() {
    let old = generation(3, 10, 3);
    let cur = generation(14, 40, 9); // 11 ahead: a 4-bit compare said "older"
    let mut rig = Rig::new();
    for p in 0..14 {
        rig.deliver(&cur, p);
    }
    let (e, _) = rig.deliver(&old, 5);
    assert!(!e.accepted);
    for p in [0u8, 5, 13] {
        let (e, acked) = rig.deliver(&cur, p);
        assert!(e.accepted && acked, "retransmitted pass {p} dropped");
    }
}

/// A genuine datagram whose payload cannot be a CDF 5/3 pass.
fn garbage_datagram(generation: u16, label: u32, pass: u8, wire_seq: u32) -> Vec<u8> {
    raw_datagram(
        (TILE_X, TILE_Y),
        Codec::Cdf53,
        generation,
        label,
        pass,
        &[0xAB; 5],
        wire_seq,
    )
}

fn deliver_all(rig: &mut Rig, g: &Generation, passes: std::ops::Range<u8>) -> Option<Vec<u8>> {
    let mut last = None;
    for p in passes.filter(|p| g.sent.contains(p)) {
        let (e, acked) = rig.deliver(g, p);
        assert!(
            e.accepted && acked,
            "gen {} label {} pass {p}: accepted={} acked={acked}",
            g.generation,
            g.label,
            e.accepted
        );
        last = e.rgba.or(last);
    }
    last
}

// ---------------------------------------------------------------------------
// One bad label must not freeze a tile.
// ---------------------------------------------------------------------------

/// A datagram of a different generation whose label is far ahead but whose
/// payload is garbage must not become the tile's label: every genuine later
/// generation would then read as older and never be acknowledged.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn a_garbage_datagram_with_a_far_label_does_not_freeze_the_tile() {
    let g1 = generation(1, 100, 3);
    let g3 = generation(3, 110, 9);
    let mut rig = Rig::new();
    deliver_all(&mut rig, &g1, 0..4);

    let ws = rig.next_wire_seq;
    rig.next_wire_seq += 1;
    let (e, acked) = rig.deliver_bytes(garbage_datagram(2, 1_000_100, 0, ws), ws);
    assert!(!e.accepted, "garbage must not be accepted");
    assert!(acked, "but its bundle arrived");

    let last = deliver_all(&mut rig, &g3, 0..14);
    assert_eq!(last.unwrap(), model_render(&g3));
}

/// With nothing received yet there is no yardstick: the first datagram of a
/// session is believed whatever its label.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn the_first_datagram_of_a_session_is_believed_whatever_its_label() {
    let g = generation(4, 1_000_000_000, 3);
    let mut rig = Rig::new();
    let last = deliver_all(&mut rig, &g, 0..14);
    assert_eq!(last.unwrap(), model_render(&g));
}

/// A tile unchanged for so long that its label is more than 2^29 behind the
/// newest received would, past 2^30, compare as *ahead* and reject its next
/// generation. It expires instead.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn a_held_label_that_has_aged_out_does_not_reject_the_next_generation() {
    let old = generation(2, 100, 3);
    let next_label = 100 + (1u32 << 30) + 10;
    let next = generation(3, next_label, 9);
    let mut rig = Rig::new();
    deliver_all(&mut rig, &old, 0..14);
    // Time passes on other tiles, in steps a serial comparison can follow.
    for (i, label) in [100 + (1u32 << 29), 100 + (1u32 << 30) + 5]
        .into_iter()
        .enumerate()
    {
        let ws = 9000 + i as u32;
        let dg = raw_datagram((0, 0), Codec::Solid, 0, label, 0, &[1, 2, 3, 255], ws);
        rig.deliver_bytes(dg, ws);
    }
    let last = deliver_all(&mut rig, &next, 0..14);
    assert_eq!(last.unwrap(), model_render(&next));
}

// ---------------------------------------------------------------------------
// The same generation with a newer label is new content.
// ---------------------------------------------------------------------------

/// A tile returns to CDF 5/3 on the generation number it already holds.
/// Its coefficients must not mix with the old content's, and the new
/// generation's gaps must show to NACK bookkeeping.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn an_aliased_generation_with_a_newer_label_renders_the_new_content_exactly() {
    let old = generation(5, 100, 3);
    // Sparse, so it never sends the passes whose planes the old content
    // left behind in the integrator.
    let new = sparse_generation(5, 5000, 120);
    assert!(new.sent.len() < 14 && new.sent.len() > 1, "{:?}", new.sent);
    let mut rig = Rig::new();
    deliver_all(&mut rig, &old, 0..14);
    assert!(rig.core.cdf53_incomplete_tiles(8).is_empty());

    // Only the first pass of the new content: the tile is incomplete again.
    deliver_all(&mut rig, &new, 0..1);
    let incomplete = rig.core.cdf53_incomplete_tiles(8);
    assert!(
        incomplete.iter().any(|t| (t.0, t.1) == (TILE_X, TILE_Y)),
        "the new generation's missing passes are hidden by the old one's mask"
    );

    let last = deliver_all(&mut rig, &new, 1..14);
    assert_eq!(last.unwrap(), model_render(&new));

    // And a late pass of the old content is stale, though its number matches.
    let (e, acked) = rig.deliver(&old, 7);
    assert!(!e.accepted, "old content merged into the new");
    assert!(acked, "but its bundle arrived");
}

/// CDF 5/3, then ten generations of PalRle/Solid that do not touch the CDF
/// 5/3 entry, then CDF 5/3 again: 11 generations on, which a 4-bit compare
/// reads as 5 behind.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn a_tile_returning_to_cdf53_after_other_codecs_is_accepted() {
    let before = generation(2, 100, 3);
    let after = generation(13, 400, 9);
    let mut rig = Rig::new();
    deliver_all(&mut rig, &before, 0..14);
    for (i, wire_gen) in (3u16..13).enumerate() {
        let ws = 9500 + i as u32;
        let dg = raw_datagram(
            (TILE_X, TILE_Y),
            Codec::Solid,
            wire_gen,
            150 + 10 * i as u32,
            0,
            &[9, 9, 9, 255],
            ws,
        );
        rig.deliver_bytes(dg, ws);
    }
    let last = deliver_all(&mut rig, &after, 0..14);
    assert_eq!(last.unwrap(), model_render(&after));
}

/// `Scheduler::resize` restarts every tile's generation at 0 while the client
/// keeps the state of tiles still in the grid; labels keep growing.
#[test]
#[cfg_attr(
    miri,
    ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri"
)]
fn generations_restarting_at_zero_after_a_resize_are_accepted() {
    let mut rig = Rig::new();
    // Held generation 7; the restart begins at 0 (9 "ahead" mod 16), then
    // restarts again from a held generation 0 on the same number.
    let before = generation(7, 100, 3);
    let restarted = generation(0, 300, 9);
    let restarted_again = generation(0, 700, 11);
    deliver_all(&mut rig, &before, 0..14);
    let last = deliver_all(&mut rig, &restarted, 0..14);
    assert_eq!(last.unwrap(), model_render(&restarted));
    let last = deliver_all(&mut rig, &restarted_again, 0..14);
    assert_eq!(last.unwrap(), model_render(&restarted_again));
}

// Generations in creation order, with random values (any relative
// order, any distance, including repeats of a number: the aliased case),
// labels that never decrease (and sometimes repeat across close generations:
// the tie-break), delivered in random order with random late duplicates and
// other codecs' datagrams for the same tile interleaved.
proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// For any arrival order: a datagram is accepted exactly when its
    /// generation was not created before the newest one already seen, so no
    /// pass of the newest generation is ever dropped; and the final pixels are
    /// the newest generation's.
    #[test]
    #[cfg_attr(miri, ignore = "CDF 5/3 reconstruction of whole tiles takes over two minutes under Miri")]
    fn newest_generation_always_wins(
        shuffled in Just((0u16..16).collect::<Vec<u16>>()).prop_shuffle(),
        count in 2usize..7,
        label_steps in prop::collection::vec(0u32..40, 7),
        // 0: a fresh number, 1: reuse an earlier generation's number
        alias_picks in prop::collection::vec((any::<bool>(), 0usize..7), 7),
        succ in prop::collection::vec(1u16..4, 7),
        // (generation index, pass) arrivals for the older generations
        older in prop::collection::vec((0usize..6, 0u8..14), 0..30),
        newest_order in Just((0u8..14).collect::<Vec<u8>>()).prop_shuffle(),
        slots in prop::collection::vec(0usize..64, 30),
        dup_picks in prop::collection::vec(0usize..64, 0..10),
        other_codec_at in prop::collection::vec(0usize..64, 0..4),
    ) {
        let mut label = 100u32;
        let mut all: Vec<Generation> = Vec::new();
        for i in 0..count {
            let (generation_no, new_label) = if i == 0 {
                (shuffled[0], label)
            } else {
                let prev = &all[i - 1];
                let step = label_steps[i];
                if step == 0 {
                    // Same label as the previous generation: they were sent
                    // within one server frame, so a few generations apart.
                    (prev.generation.wrapping_add(succ[i]), prev.label)
                } else {
                    let (alias, which) = alias_picks[i];
                    let g = if alias { all[which % i].generation } else { shuffled[i] };
                    (g, prev.label + step)
                }
            };
            label = new_label;
            all.push(generation(generation_no, label, 20 + i as u32));
        }
        let newest = count - 1;

        // Build the arrival list: (generation index, pass).
        let mut arrivals: Vec<(usize, u8)> = newest_order
            .iter()
            .map(|p| (newest, *p))
            .collect();
        for (n, (gi, p)) in older.iter().enumerate() {
            let gi = gi % newest;
            let at = slots[n % slots.len()] % (arrivals.len() + 1);
            arrivals.insert(at, (gi, *p));
        }
        for pick in &dup_picks {
            let src = arrivals[pick % arrivals.len()];
            let at = (pick * 7) % (arrivals.len() + 1);
            arrivals.insert(at.max(1), src);
        }
        // Positions at which a Solid datagram for the same tile intervenes.
        let solid_at: std::collections::HashSet<usize> =
            other_codec_at.iter().map(|a| a % (arrivals.len() + 1)).collect();

        let mut rig = Rig::new();
        let mut newest_seen = 0usize;
        let mut last_newest_rgba = None;
        for (n, (gi, pass)) in arrivals.iter().enumerate() {
            if solid_at.contains(&n) {
                let ws = 50_000 + n as u32;
                let dg = raw_datagram(
                    (TILE_X, TILE_Y), Codec::Solid, (n % 16) as u16,
                    all[newest_seen].label, 0, &[1, 2, 3, 255], ws,
                );
                rig.deliver_bytes(dg, ws);
            }
            let g = &all[*gi];
            let (effect, acked) = rig.deliver(g, *pass);
            // Created no earlier than the newest generation seen so far.
            let expect = *gi >= newest_seen;
            newest_seen = newest_seen.max(*gi);
            prop_assert_eq!(
                effect.accepted, expect,
                "gen index {} (gen {}, label {}) pass {}: accepted={} but newest so far is {} (gen {}, label {})",
                gi, g.generation, g.label, pass, effect.accepted,
                newest_seen, all[newest_seen].generation, all[newest_seen].label
            );
            prop_assert!(acked, "every arrived bundle is acknowledged, accepted or not");
            if *gi == newest {
                last_newest_rgba = effect.rgba.or(last_newest_rgba);
            }
        }
        let want = model_render(&all[newest]);
        prop_assert_eq!(last_newest_rgba.expect("newest rendered"), want);
    }
}
