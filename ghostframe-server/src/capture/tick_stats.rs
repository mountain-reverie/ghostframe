// SPDX-License-Identifier: AGPL-3.0-or-later
//! Per-tick cost counters for the capture path (damage-driven encoding PR 0).
//!
//! These are plain integers bumped at the explicit copy and allocation sites
//! of one tick, then read and reset by the capture loop. They are not a global
//! allocator hook: they count the sites the damage-driven plan removes (the
//! full-root copy, gone on the SHM path since PR 2; the cursor image; the
//! damage tile set and list), so a later PR that drops one of them shows up
//! as a drop in the counter.

/// What one capture tick copied and allocated at the counted sites.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TickStats {
    /// Bytes memcpy'd or read into freshly allocated buffers by the capture
    /// path: the cursor image, and the whole root on the `GetImage` fallback
    /// (the reply buffer). The MIT-SHM grab writes into a pooled slot and
    /// copies nothing here (before PR 2 it was a `to_vec` of the segment).
    pub bytes_copied: u64,
    /// Heap allocations at the counted sites.
    pub allocs: u32,
    /// Bytes the X server wrote into the frame this tick: the whole root for
    /// a full grab, the sum of the row bands for a band grab (damage-driven
    /// encoding PR 5). Written by the X server, not copied by this process,
    /// so it is not part of `bytes_copied`.
    pub bytes_grabbed: u64,
    /// Grab requests sent this tick (one per band, one for a full grab); all
    /// of a tick's requests are pipelined and read back together.
    pub grab_requests: u32,
}

impl TickStats {
    /// Record one allocation of `bytes` filled by a copy.
    pub(crate) fn alloc_copy(&mut self, bytes: usize) {
        self.bytes_copied += bytes as u64;
        self.allocs += 1;
    }

    /// Record one allocation whose bytes are not part of `bytes_copied`.
    pub(crate) fn alloc(&mut self) {
        self.allocs += 1;
    }

    /// Fold `other` into `self`.
    pub(crate) fn add(&mut self, other: TickStats) {
        self.bytes_copied += other.bytes_copied;
        self.allocs += other.allocs;
        self.bytes_grabbed += other.bytes_grabbed;
        self.grab_requests += other.grab_requests;
    }
}

/// CPU time (user + system) consumed by the calling thread, in microseconds.
/// Only meaningful as a difference between two calls on the same thread.
pub(crate) fn thread_cpu_us() -> u64 {
    // SAFETY: `rusage` is plain C data for which all-zero is valid;
    // `getrusage` only writes through the pointer to that local, and
    // RUSAGE_THREAD is Linux-specific (this crate targets Linux).
    let (rc, ru) = unsafe {
        let mut ru: libc::rusage = std::mem::zeroed();
        (libc::getrusage(libc::RUSAGE_THREAD, &mut ru), ru)
    };
    if rc != 0 {
        return 0;
    }
    let tv = |t: libc::timeval| (t.tv_sec as u64) * 1_000_000 + t.tv_usec as u64;
    tv(ru.ru_utime) + tv(ru.ru_stime)
}
