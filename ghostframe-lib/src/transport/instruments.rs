// SPDX-License-Identifier: AGPL-3.0-or-later
//! Transport instruments for the `cumulative emit` log line and the
//! browserless harness. MEASUREMENT ONLY: nothing here is read by a
//! scheduling, pacing, loss or congestion decision, and nothing changes a
//! byte on the wire. These are the readings the D1 redesign is judged
//! against (offered load by class against quinn's departures, FIFO depth,
//! enqueue-to-departure lag, which term bound the budget).
//!
//! Everything is bounded and O(1) per datagram or per turn.

use crate::transport::reliable_emitter::emission_queue::WireClass;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Offered bytes by class
// ---------------------------------------------------------------------------

/// Wire bytes handed to quinn, by what they were for.
///
/// Billed at the moment a datagram is accepted by quinn's send queue (not
/// when the scheduler or emitter produced it), and billed at wire size: the
/// datagram as given to the transport, plus the WebTransport quarter-stream
/// id varint in `overhead`. So `total()` equals the session's
/// `WebTransportServer::datagram_bytes_enqueued` exactly, and a class that
/// goes unbilled makes that identity fail.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct OfferedBytes {
    pub bytes: [u64; WireClass::COUNT],
    /// Billing entries per class: one per record, and one `Control` entry per
    /// bundle for its frame header. Not the number of datagrams quinn took;
    /// that is `bundles`.
    pub datagrams: [u64; WireClass::COUNT],
    /// Bundles accepted by quinn: one datagram each, and one departure-tracker
    /// entry each.
    pub bundles: u64,
    /// WebTransport framing added in front of every datagram.
    pub overhead: u64,
}

impl OfferedBytes {
    pub fn bill(&mut self, class: WireClass, datagram_len: usize, framing_len: usize) {
        let i = class.index();
        self.bytes[i] += datagram_len as u64;
        self.datagrams[i] += 1;
        self.overhead += framing_len as u64;
    }

    pub fn of(&self, class: WireClass) -> u64 {
        self.bytes[class.index()]
    }

    /// Everything billed: every class plus framing overhead.
    pub fn total(&self) -> u64 {
        self.bytes.iter().sum::<u64>() + self.overhead
    }
}

// ---------------------------------------------------------------------------
// Enqueue -> departure lag
// ---------------------------------------------------------------------------

/// Log-linear histogram of durations in microseconds: exact below 4 us, then
/// four sub-buckets per octave (a reading is within 25 % of the truth).
/// Fixed size, O(1) record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LagHistogram {
    buckets: [u64; Self::BUCKETS],
    count: u64,
    max_us: u64,
}

impl Default for LagHistogram {
    fn default() -> Self {
        Self {
            buckets: [0; Self::BUCKETS],
            count: 0,
            max_us: 0,
        }
    }
}

impl LagHistogram {
    const BUCKETS: usize = 160;

    fn index(us: u64) -> usize {
        if us < 4 {
            return us as usize;
        }
        let o = 63 - us.leading_zeros() as usize; // floor(log2), >= 2
        let sub = ((us >> (o - 2)) & 3) as usize;
        (4 + (o - 2) * 4 + sub).min(Self::BUCKETS - 1)
    }

    /// Upper edge (exclusive) of bucket `i`, in microseconds.
    fn upper_us(i: usize) -> u64 {
        if i < 4 {
            return i as u64 + 1;
        }
        let o = (i - 4) / 4 + 2;
        let sub = ((i - 4) % 4) as u64;
        (5 + sub) << (o - 2)
    }

    pub(crate) fn record(&mut self, d: Duration) {
        let us = d.as_micros().min(u64::MAX as u128) as u64;
        self.buckets[Self::index(us)] += 1;
        self.count += 1;
        self.max_us = self.max_us.max(us);
    }

    pub(crate) fn count(&self) -> u64 {
        self.count
    }

    pub(crate) fn max_us(&self) -> u64 {
        self.max_us
    }

    /// The `q`-quantile (0..=1) as the upper edge of the bucket holding it,
    /// capped at the exact maximum. Zero with no samples.
    pub(crate) fn quantile_us(&self, q: f64) -> u64 {
        if self.count == 0 {
            return 0;
        }
        let target = ((self.count as f64) * q).ceil().max(1.0) as u64;
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= target {
                return Self::upper_us(i).min(self.max_us.max(1));
            }
        }
        self.max_us
    }
}

// ---------------------------------------------------------------------------
// FIFO depth series
// ---------------------------------------------------------------------------

const SLICE_CAP: usize = 64;

#[derive(Debug, Clone, Copy)]
struct Slice {
    /// Slice index: covers `[idx * width, (idx + 1) * width)` microseconds
    /// since the first sample.
    idx: u64,
    n: f64,
    st: f64,
    sd: f64,
    std: f64,
    stt: f64,
}

/// FIFO depth readings, one per loop turn after the drain: max, a
/// time-weighted mean (each reading is held until the next) and a least
/// squares slope over the last quarter of the observed time.
///
/// Bounded: the slope is kept as regression sums in at most `SLICE_CAP`
/// time slices whose width doubles (merging neighbours) when they run out, so
/// memory is constant however long the session runs, and a record is O(1)
/// amortised.
#[derive(Debug, Clone)]
pub(crate) struct FifoSeries {
    t0: Option<Instant>,
    last: Option<(Instant, u64)>,
    samples: u64,
    nonempty: u64,
    /// Microseconds the FIFO stood non-empty, each reading held until the next.
    nonempty_us: u128,
    max: u64,
    weighted_byte_us: u128,
    width_us: u64,
    slices: Vec<Slice>,
}

impl Default for FifoSeries {
    fn default() -> Self {
        Self {
            t0: None,
            last: None,
            samples: 0,
            nonempty: 0,
            nonempty_us: 0,
            max: 0,
            weighted_byte_us: 0,
            width_us: 1_000,
            slices: Vec::with_capacity(SLICE_CAP + 1),
        }
    }
}

impl FifoSeries {
    pub(crate) fn record(&mut self, now: Instant, depth: u64) {
        let t0 = *self.t0.get_or_insert(now);
        if let Some((tp, dp)) = self.last {
            let dt = now.saturating_duration_since(tp).as_micros();
            self.weighted_byte_us += dp as u128 * dt;
            if dp > 0 {
                self.nonempty_us += dt;
            }
        }
        self.last = Some((now, depth));
        self.samples += 1;
        if depth > 0 {
            self.nonempty += 1;
        }
        self.max = self.max.max(depth);

        let t_us = now.saturating_duration_since(t0).as_micros() as u64;
        let idx = t_us / self.width_us;
        let t = t_us as f64 / 1e6;
        let d = depth as f64;
        match self.slices.last_mut() {
            Some(s) if s.idx == idx => {
                s.n += 1.0;
                s.st += t;
                s.sd += d;
                s.std += t * d;
                s.stt += t * t;
            }
            _ => {
                self.slices.push(Slice {
                    idx,
                    n: 1.0,
                    st: t,
                    sd: d,
                    std: t * d,
                    stt: t * t,
                });
                if self.slices.len() > SLICE_CAP {
                    self.coarsen();
                }
            }
        }
    }

    /// Double the slice width and merge neighbours that now share an index.
    fn coarsen(&mut self) {
        self.width_us *= 2;
        let mut out: Vec<Slice> = Vec::with_capacity(SLICE_CAP + 1);
        for s in self.slices.drain(..) {
            let idx = s.idx / 2;
            match out.last_mut() {
                Some(o) if o.idx == idx => {
                    o.n += s.n;
                    o.st += s.st;
                    o.sd += s.sd;
                    o.std += s.std;
                    o.stt += s.stt;
                }
                _ => out.push(Slice { idx, ..s }),
            }
        }
        self.slices = out;
    }

    pub(crate) fn samples(&self) -> u64 {
        self.samples
    }

    /// Readings with a non-empty FIFO: turns that ended quinn-limited. That
    /// is cwnd-limited OR held back by quinn's own pacer: both leave datagrams
    /// queued (`connection/mod.rs:608` and `:617-625` both set
    /// `congestion_blocked`), and this cannot tell them apart.
    pub(crate) fn nonempty(&self) -> u64 {
        self.nonempty
    }

    /// Microseconds the FIFO stood non-empty (the time-weighted counterpart
    /// of [`Self::nonempty`], with the same reading-held-until-next rule as
    /// the mean).
    pub(crate) fn nonempty_us(&self) -> u64 {
        self.nonempty_us.min(u64::MAX as u128) as u64
    }

    pub(crate) fn max(&self) -> u64 {
        self.max
    }

    /// Microseconds between the first and last reading.
    pub(crate) fn window_us(&self) -> u64 {
        match (self.t0, self.last) {
            (Some(t0), Some((tl, _))) => tl.saturating_duration_since(t0).as_micros() as u64,
            _ => 0,
        }
    }

    pub(crate) fn time_weighted_mean(&self) -> f64 {
        let w = self.window_us();
        if w == 0 {
            return 0.0;
        }
        self.weighted_byte_us as f64 / w as f64
    }

    /// Bytes per second, least squares over readings in the last 25 % of the
    /// observed time (to slice granularity: at least eight slices once the
    /// slice table has filled). Zero when fewer than two readings or no
    /// spread in time.
    pub(crate) fn slope_last_quarter(&self) -> f64 {
        let w = self.window_us();
        let from_us = w - w / 4;
        let (mut n, mut st, mut sd, mut std, mut stt) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for s in self
            .slices
            .iter()
            .filter(|s| s.idx * self.width_us >= from_us)
        {
            n += s.n;
            st += s.st;
            sd += s.sd;
            std += s.std;
            stt += s.stt;
        }
        let denom = n * stt - st * st;
        if n < 2.0 || denom.abs() < 1e-12 {
            return 0.0;
        }
        (n * std - st * sd) / denom
    }
}

// ---------------------------------------------------------------------------
// Losses already reported to goog_cc
// ---------------------------------------------------------------------------

/// Most flushed-loss `wire_seq`s remembered: twice the ledger's tombstone
/// capacity (`TRANSMISSION_LEDGER_CAPACITY`, 16 384), so a late
/// acknowledgement the ledger can still classify as late finds its loss here
/// if it was reported.
const FLUSHED_CAP: usize = 32_768;

/// The `wire_seq`s of losses already handed to goog_cc, newest
/// `FLUSHED_CAP` only. Lets a late acknowledgement be classified as
/// "arrived after the estimator was told" in O(1). Observability only.
#[derive(Debug, Default)]
pub(crate) struct FlushedLosses {
    set: std::collections::HashSet<u32>,
    order: VecDeque<u32>,
}

impl FlushedLosses {
    pub(crate) fn insert(&mut self, wire_seq: u32) {
        if self.set.insert(wire_seq) {
            self.order.push_back(wire_seq);
            while self.order.len() > FLUSHED_CAP {
                if let Some(old) = self.order.pop_front() {
                    self.set.remove(&old);
                }
            }
        }
    }

    /// True (and forgets it) when `wire_seq` was reported as lost.
    pub(crate) fn take(&mut self, wire_seq: u32) -> bool {
        // `order` keeps a stale entry; it is trimmed by the cap, and removing
        // an absent key from the set on trim is a no-op.
        self.set.remove(&wire_seq)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.set.len()
    }
}

// ---------------------------------------------------------------------------
// Admission: which rate, and what stopped it
// ---------------------------------------------------------------------------

/// Which input set the admission rate `R`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetTerm {
    /// The estimate set the rate.
    Pacer,
    /// The one-datagram-per-tick floor beat the estimate.
    Floor,
    /// A probe window's target exceeded the estimate.
    Probe,
}

/// Windows `InstrumentSummary::probe_windows` keeps.
pub(crate) const PROBE_WINDOWS_KEPT: usize = 32;

/// One closed probe window: what goog_cc asked for and what the sender put on
/// the way.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ProbeWindow {
    /// Requested rate, bits per second of countable bytes.
    pub target_bps: u64,
    /// The window's length.
    pub duration_us: u64,
    /// Tagged bytes handed to quinn inside it.
    pub bytes_sent: u64,
    /// Tagged datagrams handed to quinn inside it.
    pub packets_sent: u64,
    /// An admission pass inside the window found nothing left to send: the
    /// frame was smaller than the cluster, so a short fill says nothing about
    /// the rate. A window that was never starved had backlog throughout.
    pub starved: bool,
}

impl ProbeWindow {
    /// Bytes sent over bytes requested (`target x duration`). 1.0 is a full
    /// cluster.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn fill(&self) -> f64 {
        let want = self.target_bps as f64 / 8.0 * self.duration_us as f64 / 1e6;
        if want > 0.0 {
            self.bytes_sent as f64 / want
        } else {
            0.0
        }
    }
}

/// The model controller (D1 design A) as a scene sees it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ModelProbe {
    /// Sends after an idle of at most `t_hold`: held the estimate, restart gain.
    pub restarts_hold: u64,
    /// Sends after an idle past `t_hold`: resumed from a fraction of it.
    pub restarts_cold: u64,
    /// The window's rate `R_w` last published, bytes per second of wire bytes.
    pub rate_bytes_per_s: u64,
    /// The gain last published, thousandths.
    pub gain_milli: u64,
    /// The controller's own counters (persistent congestion, peak in-flight).
    pub stats: crate::transport::model_controller::ModelStats,
}

/// Admission passes ("pumps") counted twice over: by the term that set the
/// rate, and, for the passes that ended with work still waiting, by what held
/// the rest back.
///
/// The second family is the question the per-tick budget could not answer.
/// `gate_depth` says quinn's FIFO already held `D_target` (the rate is not
/// the limit: quinn is); `gate_tokens` says the bucket was empty (the rate
/// is); `gate_rejected` says quinn refused a datagram outright (its buffer is
/// full, which the gate exists to make impossible).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BudgetBinding {
    pub pacer: u64,
    pub floor: u64,
    pub probe: u64,
    /// Passes that ended with work waiting because the FIFO stood at `D_target`.
    pub gate_depth: u64,
    /// Passes that ended with work waiting because the bucket was empty.
    pub gate_tokens: u64,
    /// Passes that ended because quinn refused a datagram.
    pub gate_rejected: u64,
}

impl BudgetBinding {
    pub fn note_rate(&mut self, term: BudgetTerm) {
        match term {
            BudgetTerm::Pacer => self.pacer += 1,
            BudgetTerm::Floor => self.floor += 1,
            BudgetTerm::Probe => self.probe += 1,
        }
    }

    /// Passes counted, by rate term.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn ticks(&self) -> u64 {
        self.pacer + self.floor + self.probe
    }
}

/// What the admission gate did, in numbers a scene can hold it to.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionCounters {
    /// Admission passes run.
    pub pumps: u64,
    /// Datagrams of the gated classes handed to quinn and accepted.
    pub datagrams_admitted: u64,
    /// Largest `D_target` any pass used, bytes. The bound the FIFO is held to
    /// is this plus one datagram.
    pub d_target_max: u64,
    /// `D_target` at the last pass.
    pub d_target_last: u64,
    /// One datagram on the wire, framing included, as the last pass sized
    /// the gate: the "plus one datagram" the FIFO bound allows.
    pub mtu: u64,
    /// Datagrams of the gated classes accepted by quinn while its FIFO
    /// already held `D_target` or more. Zero by construction: the check
    /// precedes every send. Counted at the send, from quinn's own reading,
    /// not from the gate's, so a gate that is bypassed shows here.
    pub depth_violations: u64,
    /// Turns that ended with work admission could have sent: the scheduler
    /// or the retransmit queue had some, and the bucket held a datagram.
    pub backlog_turns: u64,
    /// Of those, turns that ended with quinn's FIFO empty: quinn was idle
    /// while admission held work and the tokens to send it. Zero when the
    /// FIFO is refilled after every drain.
    pub starved_turns: u64,
    /// Wire bytes charged to the bucket by the gate (every gated datagram).
    pub charged_bytes: u64,
    /// Wire bytes charged without being asked (H.264 frames).
    pub soft_charged_bytes: u64,
    /// Datagrams sent without the gate (H.264 frames, control datagrams)
    /// that quinn accepted while its FIFO already held `D_target` or more:
    /// the depth the gate cannot hold because something bypassed it. Nonzero
    /// is expected while video plays; the bound P2a states is for the gated
    /// classes.
    pub ungated_at_depth: u64,
    /// Short bundles (`len + 64 < max_dg`) quinn accepted while its FIFO was
    /// non-empty and the previous accepted bundle was short too: the pairs
    /// that can share one QUIC packet and so one loss. Observability only.
    pub short_bundle_shared_risk: u64,
}

// ---------------------------------------------------------------------------
// ECN
// ---------------------------------------------------------------------------

/// What quinn put on its transmits, across ALL connections (the count is taken
/// in `drain_outbound`, which polls every connection; production runs one).
/// quinn abandoning ECN is fixed by construction here, not a finding about the
/// path: inbound ECN is hard-wired to `None` (`handle_datagram(.., None, ..)`)
/// and `encode_frame_append` carries no ECN codepoint either way, so the peer
/// can never echo counts and the first ACK without them disables ECN.
/// quinn-proto 0.11.14 keeps its ECN
/// validation state in `PathData::sending_ecn` (`connection/paths.rs:20`),
/// which is `pub(super)`; the only accessor, `Connection::using_ecn`
/// (`connection/mod.rs:3632`), is `#[cfg(test)] pub(crate)`. Nothing public
/// exposes the state, and `ConnectionStats` carries no ECN counters. What is
/// observable is `Transmit::ecn`: quinn marks transmits ECT(0) while it
/// believes ECN works (it starts true, `paths.rs:73`) and sends them unmarked
/// once validation has failed or been abandoned.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EcnObservation {
    /// Transmits quinn asked to be sent as ECT(0).
    pub ect0_tx: u64,
    /// Transmits with no ECN codepoint.
    pub unmarked_tx: u64,
    /// Whether the most recent transmit was marked: `true` means quinn still
    /// considered ECN usable at the last poll, `false` that it had stopped
    /// (validation failed, or the peer's ACKs carried no ECN counts) or had
    /// not sent anything yet.
    pub last_marked: bool,
}

impl EcnObservation {
    pub fn note(&mut self, marked: bool) {
        if marked {
            self.ect0_tx += 1;
        } else {
            self.unmarked_tx += 1;
        }
        self.last_marked = marked;
    }
}

// ---------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------

/// Where the repair bytes of a run went (measurement only). Rows
/// and wire bytes are counted when a row is sent, by cause; the planned rows
/// are split further into what a symbol of average length would cost, the
/// padding to the block's longest symbol, and the headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockRepairSplit {
    /// Blocks sized (`r` decided), their `k`, `k_eff = ceil(sum(len) / max(len))`
    /// and symbol bytes summed.
    pub blocks: u64,
    pub sum_k: u64,
    pub sum_k_eff: u64,
    pub sum_len: u64,
    /// Blocks by `k_eff`, in the buckets of `block_k_bucket_range`.
    pub k_eff_buckets: [u32; 24],
    /// Blocks whose symbols are not all one length (`k_eff < k`).
    pub blocks_mixed: u64,
    /// Blocks with an H.264 source, and of those the ones with `k_eff != k`.
    pub blocks_h264: u64,
    pub blocks_h264_k_eff_ne_k: u64,
    /// Rows the sizer decided over those blocks, the count cap's rows
    /// (`ceil(k / 4)`, 1..=32) over the same blocks, and the rows of the
    /// declined-share trim among the decided ones.
    pub rows_decided: u64,
    pub rows_count_cap: u64,
    pub rows_trim: u64,
    /// The rule's own rows (before trim and the step limit) over the same
    /// blocks, and the blocks by exact `k`.
    pub rows_rule: u64,
    pub k_hist: [u32; 256],
    /// Rows and wire bytes sent, by cause: `initial`, `request`, `pto`, `t_lr`, `other`, in that
    /// index order.
    pub rows: [u64; 5],
    pub bytes: [u64; 5],
    /// The initial rows' payload bytes (thousandths) at `sum(len) / k` per
    /// row, and the padding above that; their headers in whole bytes.
    pub initial_ideal_milli: u64,
    pub initial_pad_milli: u64,
    pub initial_header_bytes: u64,
    /// Blocks the cap on `r` by symbol bytes bound (TB1).
    pub adapt_cap_bytes: u64,
}

impl Default for BlockRepairSplit {
    fn default() -> Self {
        Self {
            blocks: 0,
            sum_k: 0,
            sum_k_eff: 0,
            sum_len: 0,
            k_eff_buckets: [0; 24],
            blocks_mixed: 0,
            blocks_h264: 0,
            blocks_h264_k_eff_ne_k: 0,
            rows_decided: 0,
            rows_count_cap: 0,
            rows_trim: 0,
            rows_rule: 0,
            k_hist: [0; 256],
            rows: [0; 5],
            bytes: [0; 5],
            initial_ideal_milli: 0,
            initial_pad_milli: 0,
            initial_header_bytes: 0,
            adapt_cap_bytes: 0,
        }
    }
}

/// A plain-data snapshot of every instrument, for the log line and the
/// harness result. `Copy` so it can ride in `TransportProbe`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InstrumentSummary {
    /// Microseconds between the first and last FIFO reading: the divisor for
    /// every "per second" figure.
    pub window_us: u64,
    pub fifo_samples: u64,
    /// Largest reading taken after a drain (one per loop turn).
    pub fifo_depth_max: u64,
    /// Largest depth seen at the moment a datagram was accepted.
    pub fifo_depth_peak_at_enqueue: u64,
    /// Time-weighted mean depth, bytes.
    pub fifo_depth_mean: u64,
    /// Least-squares slope over the last quarter of the window, bytes/s.
    pub fifo_depth_slope_last_quarter_bps: i64,
    /// Turns that ended with a non-empty FIFO: quinn-limited, meaning
    /// cwnd-limited OR held by quinn's pacer (not distinguishable).
    pub quinn_limited_turns: u64,
    /// Microseconds the FIFO stood non-empty (time-weighted counterpart).
    pub quinn_limited_us: u64,
    pub offered: OfferedBytes,
    /// Bytes quinn accepted into its datagram queue since the live session
    /// began (the session counter minus its value at HELLO).
    pub quinn_bytes_enqueued: u64,
    /// `quinn_bytes_enqueued` minus what was still queued at the last reading.
    pub quinn_bytes_departed: u64,
    pub lag_samples: u64,
    pub lag_p50_us: u64,
    pub lag_p95_us: u64,
    pub lag_max_us: u64,
    /// Entries the departure tracker still held at the last reading.
    pub mirror_len: u64,
    pub mirror_overflowed: u64,
    pub budget: BudgetBinding,
    pub admission: AdmissionCounters,
    /// Ledger losses (declared lost, reported to goog_cc or retracted).
    pub ledger_losses_declared: u64,
    /// Of those, handed to goog_cc.
    pub ledger_losses_flushed: u64,
    /// Confirmed, then withheld from goog_cc because they departed in a probe
    /// burst, in total and by `[tile, h264, pad][window, drain]`.
    pub ledger_losses_probe_burst: u64,
    pub ledger_losses_probe_burst_by: [[u64; 2]; 3],
    /// Declared losses by class `[queue, local, path]`: those the client's
    /// LOSS_REPORT confirmed (goog_cc is told of them, probe bursts aside) and
    /// those it never did (phantoms, dropped unreported).
    pub ledger_loss_class_confirmed: [u64; 3],
    pub ledger_loss_class_unconfirmed: [u64; 3],
    /// Declared lost, then dropped unreported because the pending list hit
    /// its cap (oldest first).
    pub ledger_losses_overflowed: u64,
    /// Declared lost, then acknowledged while still waiting to be reported:
    /// withdrawn, goog_cc never heard of them.
    pub late_acked_before_flush: u64,
    /// Declared lost, already reported to goog_cc, then acknowledged: the
    /// estimator was told about a loss that did not happen.
    pub late_acked_after_flush: u64,
    /// Late acknowledgements of losses that were neither retracted nor found
    /// among the reported ones (dropped by the pending cap, or reported so
    /// long ago the record aged out). goog_cc never heard of the former.
    /// A LOWER BOUND: the ledger keeps declared-lost entries in a ring of
    /// 16 384 tombstones, and a late acknowledgement for an evicted one
    /// resolves to nothing, so it appears only in `ledger_unknown_acks`.
    pub late_acked_unreported: u64,
    /// Verdicts issued on a record that had not departed. Zero while the
    /// ledger's expiry walk follows departure order; it guards that walk
    /// order, not the departure tracker (see `LedgerStats`).
    pub ledger_expired_before_departure: u64,
    /// Transmissions the departure tracker stamped on a ledger record.
    pub ledger_departures_stamped: u64,
    /// Transmissions the ledger's capacity cap evicted before they departed.
    pub ledger_evicted_before_departure: u64,
    /// The loss path (D1 F4 part 2): verdicts by reason, the ones later
    /// contradicted, the packet threshold now, retransmissions asked for by
    /// verdicts and by probes, and why verdicts sent nothing.
    pub loss_by_packet_threshold: u64,
    pub loss_by_time_threshold: u64,
    pub loss_by_pto: u64,
    pub ledger_spurious_losses: u64,
    /// Records in the transmissions the ledger declared lost, and in those
    /// later contradicted (see `LedgerStats::lost_records`).
    pub ledger_lost_records: u64,
    pub ledger_spurious_lost_records: u64,
    pub k_pkt: u64,
    pub k_pkt_raises: u64,
    /// FEC blocks, receive side: hand-offs to ARQ (and the share
    /// queued), REPAIR_REQUEST entries served and rows sent, DECLINED blocks
    /// handled, RECOVERED ids and DECLINED records received, requests
    /// received, the H.264 content-lost actions executed, and the `T_lr` counts.
    pub block_handoffs: u64,
    pub block_handoff_queued: u64,
    pub block_requests_served: u64,
    pub block_request_rows_sent: u64,
    pub block_declined_handled: u64,
    pub block_protected_timer_suppressed: u64,
    pub block_pto_repair_rows: u64,
    pub block_nack_on_protected: u64,
    pub block_t_lr_fired: u64,
    pub block_deferral_timeout: u64,
    pub block_content_lost_h264: u64,
    /// Blocks the table closed, by outcome (`CloseReason`).
    pub block_closed_accounted: u64,
    /// Includes `block_closed_declined_late`: declines of a block whose
    /// request was served, which the trim does not count.
    pub block_closed_declined: u64,
    pub block_closed_declined_late: u64,
    /// Blocks evicted past the table's count or byte cap, and the most
    /// symbol bytes it held.
    pub block_evicted: u64,
    pub block_cached_bytes_peak: u64,
    pub block_closed_handed_off: u64,
    pub block_closed_timed_out: u64,
    /// Blocks the packer closed with repairs decided (all but the declined
    /// ones), their source symbols (`k`) summed, and the repair rows sent
    /// (the planned ones plus the requested and PTO rows).
    pub block_packed: u64,
    pub block_k_sum: u64,
    /// The same blocks by size (`block_k_bucket_range` gives each bucket's
    /// range): what the rule's overhead is measured against.
    pub block_k_buckets: [u32; 24],
    pub block_repairs_sent: u64,
    /// Where the repair bytes went (TB0).
    pub block_split: BlockRepairSplit,
    pub fec_recovered_rx: u64,
    pub fec_declined_rx: u64,
    pub fec_repair_requests_rx: u64,
    /// The reordering window now (microseconds), its raises, and the largest
    /// departure gap (microseconds) and count a contradicted verdict showed.
    pub reo_wnd_us: u64,
    pub reo_wnd_raises: u64,
    pub reo_learned_packet: u64,
    pub reo_learned_time: u64,
    pub spurious_gap_us_max: u64,
    pub spurious_disp_max: u64,
    /// The in-window count depth, stall-skipped late acks, and packet verdicts
    /// judged inside the window by depth and by quiet.
    pub reo_depth: u64,
    pub reo_stall_skips: u64,
    pub reo_judged_depth: u64,
    pub reo_judged_quiet: u64,
    pub loss_retx_requested: u64,
    pub nack_miss_pending: u64,
    pub nack_miss_not_owed: u64,
    pub pto_probes_requested: u64,
    pub pto_fires: u64,
    pub loss_retransmits: u64,
    pub pto_probe_retransmits: u64,
    pub verdict_content_gone: u64,
    pub verdict_newer_in_flight: u64,
    pub verdict_already_queued: u64,
    pub verdict_deferred_to_pto: u64,
    pub spurious_loss: u64,
    pub spurious_pto: u64,
    /// Acknowledgements naming a `wire_seq` the ledger knows nothing of
    /// (duplicates, or declared lost and since evicted from the tombstones).
    pub ledger_unknown_acks: u64,
    /// Tombstones evicted by newer ones; each is a loss whose late
    /// acknowledgement can no longer be classified.
    pub ledger_tombstone_evictions: u64,
    /// Ledger verdicts by rule: the packet threshold (`K_PKT` departures
    /// behind the hole) and the time threshold (9/8 of a round trip old).
    pub ledger_lost_packet_threshold: u64,
    pub ledger_lost_time_threshold: u64,
    pub ecn: EcnObservation,
    /// Tile datagrams emitted at a different generation from their tile's
    /// previous one. The premise for `loss_path_resends_superseded`: zero means no
    /// tile was replaced and a zero there proves nothing.
    pub generation_replacements: u64,
    /// RTO fires for a pass whose tile had moved to another generation.
    /// Expected zero: the client drops such a pass unacknowledged.
    pub loss_path_resends_superseded: u64,
    /// The model controller's counters.
    pub model: ModelProbe,
    /// The first `PROBE_WINDOWS_KEPT` probe windows to close, in order.
    pub probe_windows: [ProbeWindow; PROBE_WINDOWS_KEPT],
    /// Windows closed, which can exceed the number kept.
    pub probe_windows_closed: u64,
    /// The estimator wrapper's own counters.
    pub bwe: crate::transport::bwe::BweStats,
    /// Per-transmission delivery-rate samples (PR-6b): the latest sample and
    /// the windowed maximum, for comparison with the estimate. Observability.
    pub delivery: crate::transport::delivery_sampler::DeliveryRateStats,
}

impl InstrumentSummary {
    /// A byte total as bytes per second over the observation window.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn per_second(&self, bytes: u64) -> f64 {
        if self.window_us == 0 {
            0.0
        } else {
            bytes as f64 * 1e6 / self.window_us as f64
        }
    }

    /// Fraction of turns that ended with queued datagrams (quinn-limited).
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn quinn_limited_turn_fraction(&self) -> f64 {
        if self.fifo_samples == 0 {
            0.0
        } else {
            self.quinn_limited_turns as f64 / self.fifo_samples as f64
        }
    }

    /// Fraction of the window the FIFO stood non-empty.
    #[cfg_attr(
        not(any(test, feature = "browserless-harness")),
        allow(
            dead_code,
            reason = "reached only by the unit tests, `harness_api` and `bench_api`"
        )
    )]
    pub fn quinn_limited_time_fraction(&self) -> f64 {
        if self.window_us == 0 {
            0.0
        } else {
            self.quinn_limited_us as f64 / self.window_us as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(base: Instant, us: u64) -> Instant {
        base + Duration::from_micros(us)
    }

    #[test]
    fn histogram_quantiles_bracket_the_truth() {
        let mut h = LagHistogram::default();
        for us in 1..=1000u64 {
            h.record(Duration::from_micros(us));
        }
        let p50 = h.quantile_us(0.5);
        let p95 = h.quantile_us(0.95);
        assert!((500..=640).contains(&p50), "p50 {p50}");
        assert!((950..=1000).contains(&p95), "p95 {p95}");
        assert_eq!(h.max_us(), 1000);
        assert_eq!(LagHistogram::default().quantile_us(0.5), 0);
    }

    #[test]
    fn fifo_series_mean_max_and_slope() {
        let base = Instant::now();
        let mut s = FifoSeries::default();
        // 0 for 1 s, then a ramp of 1000 B/s for 1 s sampled every 10 ms.
        for i in 0..=200u64 {
            let us = i * 10_000;
            let depth = if us <= 1_000_000 {
                0
            } else {
                (us - 1_000_000) / 1_000
            };
            s.record(t(base, us), depth);
        }
        assert_eq!(s.max(), 1000);
        assert_eq!(s.samples(), 201);
        let slope = s.slope_last_quarter();
        assert!((900.0..=1100.0).contains(&slope), "slope {slope}");
        let mean = s.time_weighted_mean();
        assert!((200.0..=300.0).contains(&mean), "mean {mean}");
        assert!(s.nonempty() > 0 && s.nonempty() < s.samples());
    }

    #[test]
    fn fifo_series_memory_is_bounded_over_a_long_session() {
        let base = Instant::now();
        let mut s = FifoSeries::default();
        for i in 0..100_000u64 {
            s.record(t(base, i * 5_000), i % 7);
        }
        assert!(s.slices.len() <= SLICE_CAP);
        assert!(s.slices.len() >= SLICE_CAP / 2 - 1, "{}", s.slices.len());
    }

    #[test]
    fn every_pass_lands_in_exactly_one_rate_term() {
        let mut b = BudgetBinding::default();
        for t in [
            BudgetTerm::Pacer,
            BudgetTerm::Floor,
            BudgetTerm::Probe,
            BudgetTerm::Pacer,
        ] {
            b.note_rate(t);
        }
        assert_eq!(b.ticks(), 4);
        assert_eq!((b.pacer, b.floor, b.probe), (2, 1, 1));
    }

    #[test]
    fn flushed_losses_are_taken_once_and_bounded() {
        let mut f = FlushedLosses::default();
        f.insert(7);
        f.insert(7);
        assert!(f.take(7));
        assert!(!f.take(7));
        assert!(!f.take(8));
        for i in 0..(FLUSHED_CAP as u32 + 100) {
            f.insert(i);
        }
        assert_eq!(f.len(), FLUSHED_CAP);
        assert!(!f.take(0), "the oldest aged out");
        assert!(f.take(FLUSHED_CAP as u32 + 99));
    }

    #[test]
    fn offered_total_includes_every_class_and_the_overhead() {
        let mut o = OfferedBytes::default();
        for (i, c) in WireClass::ALL.iter().enumerate() {
            o.bill(*c, 100 + i, 2);
        }
        assert_eq!(
            o.total(),
            (0..WireClass::COUNT as u64).map(|i| 100 + i).sum::<u64>()
                + 2 * WireClass::COUNT as u64
        );
    }
}
