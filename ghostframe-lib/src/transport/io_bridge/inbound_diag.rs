// SPDX-License-Identifier: AGPL-3.0-or-later
//! Counters and rate limiters for what clients send that the bridge refuses.

/// Counters and rate limiters for what a client sends that the bridge refuses or
/// cannot decode.
pub(super) struct InboundDiag {
    /// Client decode errors dropped because they named a tile the metrics grid
    /// does not have (lifetime count; rate-limited debug log). The pair is
    /// wire input; see `handle_decode_error`.
    pub(super) decode_errors_out_of_grid: u64,
    /// Client DECODE_ERRORs received, whatever they named (lifetime count).
    /// Drives the warn on `ghostframe::bench`: the first and every 64th warn,
    /// the rest log the same line at debug (the bench counts every one).
    pub(super) decode_errors_received: u64,
    /// INPUT messages with a sub-kind this build does not know (lifetime
    /// count; rate-limited warns).
    pub(super) unknown_input_subkinds: u64,
    /// Feedback messages of an unknown type (lifetime count; rate-limited warn).
    pub(super) unknown_feedback_types: u64,
    /// Feedback streams failed by a `len` over the cap (lifetime count; shares
    /// the type warn's rate limit).
    pub(super) feedback_stream_failed: u64,
    /// Client-opened streams whose stream-kind byte this build does not know
    /// (lifetime count); each was closed.
    pub(super) unknown_stream_kinds: u64,
    /// TILE_NACK entries dropped because a coordinate does not fit a tile the
    /// server can have sent (over 255).
    pub(super) nack_entries_out_of_grid: u64,
    /// Feedback messages of a known type whose body did not decode (lifetime
    /// count; debug log, the stream stays in step).
    pub(super) feedback_malformed: u64,
    /// When each of the decode-error, INPUT sub-kind and feedback-type warns
    /// last fired (see `warn_due`). These three `*_warned_at` stamps are on the
    /// real clock (`log_limit`'s
    /// limiter is wall-clock by design); every other `Instant` of the bridge is
    /// `now_std()`. Nothing compares the two.
    pub(super) decode_error_warned_at: Option<std::time::Instant>,
    pub(super) input_subkind_warned_at: Option<std::time::Instant>,
    pub(super) feedback_type_warned_at: Option<std::time::Instant>,
    /// Rate limiters (count and last warn, shared by the lines they guard):
    /// ACK datagrams that failed to decode, malformed repair-status
    /// streams, reset requests saying the client has no H.264 decoder, and
    /// client streams with an unknown stream-kind byte.
    pub(super) ack_decode_warns: crate::transport::log_limit::WarnLimiter,
    pub(super) status_malformed_warns: crate::transport::log_limit::WarnLimiter,
    pub(super) no_decoder_warns: crate::transport::log_limit::WarnLimiter,
    pub(super) unknown_stream_kind_warns: crate::transport::log_limit::WarnLimiter,
}
