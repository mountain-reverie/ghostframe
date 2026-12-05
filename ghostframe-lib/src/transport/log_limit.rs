// SPDX-License-Identifier: AGPL-3.0-or-later
//! Rate limits for the log lines a live client can make the server write at
//! wire speed: the first occurrence and every 64th are warned about, the rest
//! logged at debug with the same message and a running total. A flood from a
//! client is then about one warn in 64 on a stock deploy (`ghostframe=info`),
//! while a harness at debug still sees every one.
//!
//! Review 2026-11-25, AV-7 (the first half is `IoBridge::warn_due`'s callers;
//! this module is the part the WebTransport handler shares).

use std::time::{Duration, Instant};

/// A client-triggered warn that keeps repeating is also let through once this
/// long after the last one.
pub(crate) const LOG_WARN_INTERVAL: Duration = Duration::from_secs(10);

/// Whether the `total`-th occurrence of a client-triggered line is warned
/// about: the first, every 64th, and (so that sporadic ones on a daemon that
/// has run for days stay visible) any that comes [`LOG_WARN_INTERVAL`] or more
/// after the last warn. A flood is still about one warn in 64.
#[allow(
    clippy::disallowed_methods,
    reason = "log rate limiting is wall-clock by design (a warn at most every 10 s of real time), not protocol time"
)]
pub(crate) fn warn_due(total: u64, warned_at: &mut Option<Instant>) -> bool {
    let now = Instant::now();
    let due = total == 1
        || total.is_multiple_of(64)
        || warned_at.is_none_or(|t| now.saturating_duration_since(t) >= LOG_WARN_INTERVAL);
    if due {
        *warned_at = Some(now);
    }
    due
}

/// The count and the last warn of one kind of client-triggered line. A clone
/// shares the count: the WebTransport handler of every connection of a bridge
/// holds clones of one set, so a client that reconnects at wire speed is
/// limited like one that does not.
#[derive(Debug, Default, Clone)]
pub(crate) struct WarnLimiter(std::sync::Arc<std::sync::Mutex<(u64, Option<Instant>)>>);

impl WarnLimiter {
    /// Count one occurrence: its running total and whether to warn about it.
    pub(crate) fn hit(&self) -> (u64, bool) {
        let mut g = self.0.lock().unwrap_or_else(|p| p.into_inner());
        g.0 = g.0.saturating_add(1);
        let total = g.0;
        (total, warn_due(total, &mut g.1))
    }
}

/// Log at warn when `limiter` says so and at debug otherwise, with the same
/// fields and message and a `total` field first.
macro_rules! warn_limited {
    ($limiter:expr, target: $target:expr, $($arg:tt)+) => {{
        let (total, due) = $limiter.hit();
        if due {
            tracing::warn!(target: $target, total, $($arg)+);
        } else {
            tracing::debug!(target: $target, total, $($arg)+);
        }
    }};
    ($limiter:expr, $($arg:tt)+) => {{
        let (total, due) = $limiter.hit();
        if due {
            tracing::warn!(total, $($arg)+);
        } else {
            tracing::debug!(total, $($arg)+);
        }
    }};
}
pub(crate) use warn_limited;

/// As [`warn_limited!`] for a line that is info when due and debug otherwise.
macro_rules! info_limited {
    ($limiter:expr, $($arg:tt)+) => {{
        let (total, due) = $limiter.hit();
        if due {
            tracing::info!(total, $($arg)+);
        } else {
            tracing::debug!(total, $($arg)+);
        }
    }};
}
pub(crate) use info_limited;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_and_every_64th_are_due_and_the_rest_are_not() {
        let l = WarnLimiter::default();
        let due: Vec<u64> = (0..200)
            .filter_map(|_| {
                let (total, due) = l.hit();
                due.then_some(total)
            })
            .collect();
        assert_eq!(due, [1, 64, 128, 192]);
    }

    #[test]
    fn a_clone_shares_the_count() {
        let a = WarnLimiter::default();
        let b = a.clone();
        assert_eq!(a.hit(), (1, true));
        assert_eq!(b.hit(), (2, false), "the second hit is not the first");
        assert_eq!(a.hit(), (3, false));
    }

    #[test]
    fn a_sporadic_one_after_the_interval_is_due() {
        let mut at = Some(Instant::now() - LOG_WARN_INTERVAL - Duration::from_millis(1));
        assert!(warn_due(70, &mut at));
        assert!(!warn_due(71, &mut at), "and the window restarts");
    }
}
