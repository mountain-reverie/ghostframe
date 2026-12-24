// SPDX-License-Identifier: AGPL-3.0-or-later
//! Who may connect: the tailnet peer access rule, in one place.
//!
//! Being on the tailnet is not enough. By default only peers owned by the
//! user who owns this node are admitted -- the user who logged it in, or who
//! owns the auth key it joined with -- and `GHOSTFRAME_ALLOWED_USERS` (see
//! [`crate::config::AccessConfig`]) adds more users and tags to that. The
//! QUIC listener and the embedded web server both ask [`AccessPolicy::decide`];
//! there is no second copy of the rule, in Go or anywhere else.
//!
//! # The rule
//!
//! - A peer the tailnet cannot identify, or whose lookup failed, is refused.
//! - A **tagged** peer is identified by its tags, not by a user, which is
//!   Tailscale's own semantics: tags replace the user. It is admitted only
//!   if one of its tags is listed. Its owning user is never consulted, so a
//!   tagged device cannot pass as the owner.
//! - An **untagged** peer is admitted if its owning user is this node's
//!   owner -- compared by stable numeric user ID, never by display or login
//!   name -- or if its login name is listed.
//! - A tagged *node* has no owning user. It then admits only listed peers,
//!   and with an empty list, nobody.
//!
//! # Identity sources
//!
//! [`PeerIdentitySource`] answers "who is the peer at this IP?". Production
//! uses tsnet's WhoIs. Identifying a peer by its tailnet IP is sound because
//! WireGuard only accepts an inner source address from the peer whose
//! AllowedIPs contain it; an address behind a subnet router belongs to no
//! node, so WhoIs finds nothing and the peer is refused.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::AccessConfig;
pub use crate::transport::ghostbridge::{PeerIdentity, WhoIsError};

/// The outcome of asking who a peer is.
pub type PeerLookup = Result<PeerIdentity, WhoIsError>;

/// How long an admission is remembered for a peer IP.
pub(crate) const ALLOW_TTL: Duration = Duration::from_secs(30);
/// How long a refusal is remembered. Short, so a peer that has just been
/// added to the list is not kept out for long; non-zero, so a refused peer
/// retrying in a loop does not cost a lookup per packet.
pub(crate) const DENY_TTL: Duration = Duration::from_secs(5);
/// Minimum gap between two denial log lines for the same peer IP.
pub(crate) const DENIAL_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Peers the denial log tracks for its per-peer rate limit. A peer arriving
/// when it is full is not tracked, and falls under the global budget only.
const DENIAL_LOG_CAPACITY: usize = 256;
/// Refusal lines per [`DENIAL_LOG_INTERVAL`] across all peers. A peer that
/// can send from many addresses (a subnet router) would otherwise get one
/// line per address; past the budget refusals are counted and summarised.
const DENIAL_LOG_GLOBAL_BUDGET: u32 = 32;
/// Decisions the cache holds. Past it (after dropping expired entries) a
/// decision is simply not cached; the next attempt looks the peer up again.
const DECISION_CACHE_CAPACITY: usize = 4096;
/// Identity lookups outstanding at once. Past it a new peer's Initial is
/// dropped without a lookup, and its client retransmits.
pub(crate) const MAX_LOOKUPS_IN_FLIGHT: usize = 64;

/// This node's owning user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Owner {
    pub user_id: i64,
    pub login_name: String,
}

/// The resolved access policy: the owner plus whatever the configuration
/// adds. Built once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessPolicy {
    owner: Option<Owner>,
    logins: BTreeSet<String>,
    tags: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowReason {
    /// The peer belongs to the user who owns this node.
    Owner,
    /// The peer's user is in `GHOSTFRAME_ALLOWED_USERS`.
    ListedUser,
    /// The peer carries this listed tag.
    ListedTag(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyReason {
    /// No node in the tailnet has this address.
    UnknownPeer,
    /// The identity lookup itself failed.
    LookupFailed(String),
    /// An untagged peer of a user who is neither the owner nor listed.
    UserNotAllowed,
    /// A tagged peer none of whose tags are listed.
    TagsNotAllowed,
    /// No identity source is installed, so nobody can be identified.
    NoIdentitySource,
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownPeer => f.write_str("peer not found in the tailnet"),
            Self::LookupFailed(e) => write!(f, "identity lookup failed ({e})"),
            Self::UserNotAllowed => {
                f.write_str("user is not this node's owner and not in GHOSTFRAME_ALLOWED_USERS")
            }
            Self::TagsNotAllowed => {
                f.write_str("tagged peer, and none of its tags is in GHOSTFRAME_ALLOWED_USERS")
            }
            Self::NoIdentitySource => f.write_str("no identity source installed"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow(AllowReason),
    Deny(DenyReason),
}

impl Decision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Allow(_))
    }

    /// How long this decision may be reused for the same IP. `None` for a
    /// failed lookup: that says nothing about the peer, so the next
    /// connection attempt asks again.
    pub fn ttl(&self) -> Option<Duration> {
        match self {
            Self::Allow(_) => Some(ALLOW_TTL),
            Self::Deny(DenyReason::LookupFailed(_) | DenyReason::NoIdentitySource) => None,
            Self::Deny(_) => Some(DENY_TTL),
        }
    }
}

impl AccessPolicy {
    /// The policy for a node whose own identity is `self_identity`.
    ///
    /// A tagged node, or one reporting no valid user ID, has no owner.
    pub fn new(self_identity: &PeerIdentity, access: &AccessConfig) -> Self {
        let owner = (!self_identity.is_tagged() && self_identity.user_id > 0).then(|| Owner {
            user_id: self_identity.user_id,
            login_name: self_identity.login_name.clone(),
        });
        Self::from_parts(
            owner,
            access.allowed_logins.iter().cloned(),
            access.allowed_tags.iter().cloned(),
        )
    }

    /// Build directly from parts. Empty strings are dropped: they could only
    /// match a peer whose lookup reported nothing.
    pub fn from_parts(
        owner: Option<Owner>,
        logins: impl IntoIterator<Item = String>,
        tags: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            owner: owner.filter(|o| o.user_id > 0),
            logins: logins.into_iter().filter(|l| !l.is_empty()).collect(),
            tags: tags
                .into_iter()
                .filter(|t| t.len() > "tag:".len() && t.starts_with("tag:"))
                .collect(),
        }
    }

    pub fn owner(&self) -> Option<&Owner> {
        self.owner.as_ref()
    }

    pub fn allowed_logins(&self) -> impl Iterator<Item = &str> {
        self.logins.iter().map(String::as_str)
    }

    pub fn allowed_tags(&self) -> impl Iterator<Item = &str> {
        self.tags.iter().map(String::as_str)
    }

    /// True when no peer can ever be admitted (a tagged node with nothing
    /// listed).
    pub fn admits_no_one(&self) -> bool {
        self.owner.is_none() && self.logins.is_empty() && self.tags.is_empty()
    }

    /// The access rule. See the module documentation.
    ///
    /// Diagnostics and telemetry reuse this exact rule and keep only the
    /// owner: `AllowReason::ListedUser` and `AllowReason::ListedTag` admit
    /// ordinary sessions but never diagnostics, and a tagged/no-owner node
    /// fails closed. This is the single owner-only check for every future
    /// tailnet/session diagnostic path; there is no second auth mechanism.
    pub fn allows_diagnostics(&self, lookup: &PeerLookup) -> bool {
        matches!(self.decide(lookup), Decision::Allow(AllowReason::Owner))
    }

    pub fn decide(&self, lookup: &PeerLookup) -> Decision {
        let peer = match lookup {
            Ok(peer) => peer,
            Err(WhoIsError::NotFound) => return Decision::Deny(DenyReason::UnknownPeer),
            Err(WhoIsError::Failed(e)) => {
                return Decision::Deny(DenyReason::LookupFailed(e.clone()));
            }
        };
        if peer.is_tagged() {
            return match peer.tags.iter().find(|t| self.tags.contains(*t)) {
                Some(tag) => Decision::Allow(AllowReason::ListedTag(tag.clone())),
                None => Decision::Deny(DenyReason::TagsNotAllowed),
            };
        }
        if self
            .owner
            .as_ref()
            .is_some_and(|o| peer.user_id > 0 && o.user_id == peer.user_id)
        {
            return Decision::Allow(AllowReason::Owner);
        }
        if !peer.login_name.is_empty() && self.logins.contains(&peer.login_name) {
            return Decision::Allow(AllowReason::ListedUser);
        }
        Decision::Deny(DenyReason::UserNotAllowed)
    }

    /// Log the policy once at startup. A tagged node with nothing listed
    /// gets a WARN that says how to fix it, because it will refuse everyone.
    pub fn log_startup(&self, self_identity: &PeerIdentity, access: &AccessConfig) {
        for bad in &access.rejected {
            tracing::warn!(
                entry = %bad,
                "ignoring malformed access setting (GHOSTFRAME_ALLOWED_USERS takes login \
                 names like alice@example.com and tags like tag:ops)"
            );
        }
        tracing::info!(
            recheck_secs = access.recheck_interval.as_secs(),
            "tailnet access: connected sessions are re-checked at this interval"
        );
        let logins: Vec<&str> = self.allowed_logins().collect();
        let tags: Vec<&str> = self.allowed_tags().collect();
        match &self.owner {
            Some(o) => tracing::info!(
                owner_login = %o.login_name,
                owner_user_id = o.user_id,
                ?logins,
                ?tags,
                "tailnet access: admitting peers of this node's owner, plus the listed users and tags"
            ),
            None if self.admits_no_one() => tracing::warn!(
                node_tags = ?self_identity.tags,
                "tailnet access: this node is tagged (or reports no owning user), so it has \
                 no owner to admit, and GHOSTFRAME_ALLOWED_USERS is empty: NO peer can \
                 connect. Set GHOSTFRAME_ALLOWED_USERS to the users and tags to admit, \
                 e.g. GHOSTFRAME_ALLOWED_USERS=alice@example.com,tag:ops"
            ),
            None => tracing::warn!(
                node_tags = ?self_identity.tags,
                ?logins,
                ?tags,
                "tailnet access: this node is tagged, so it has no owner; only the users \
                 and tags in GHOSTFRAME_ALLOWED_USERS are admitted"
            ),
        }
    }
}

/// Rate-limited log of refused peers, shared by the QUIC and web paths.
///
/// INFO, at most one line per peer IP per `DENIAL_LOG_INTERVAL`, carrying
/// how many refusals it stood for. A refused client retries; one line per
/// attempt would flood the journal and, past journald's burst limit, take
/// unrelated lines down with it.
#[derive(Debug, Default)]
pub struct DenialLog {
    state: Mutex<DenialLogState>,
}

#[derive(Debug, Default)]
struct DenialLogState {
    /// Per peer: when it was last logged, and refusals since.
    seen: HashMap<IpAddr, (Instant, u64)>,
    window_start: Option<Instant>,
    lines_in_window: u32,
    /// Refusals not logged because the global budget was spent.
    over_budget: u64,
}

impl DenialLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one refusal. Returns whether it was logged (for tests).
    pub fn record(
        &self,
        now: Instant,
        ip: IpAddr,
        via: &'static str,
        lookup: Option<&PeerLookup>,
        reason: &DenyReason,
    ) -> bool {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let suppressed = match st.seen.get_mut(&ip) {
            Some((last, n)) if now.saturating_duration_since(*last) < DENIAL_LOG_INTERVAL => {
                *n += 1;
                return false;
            }
            Some((_, n)) => std::mem::take(n),
            None => 0,
        };
        // Global budget, per interval.
        let window_over = st
            .window_start
            .is_none_or(|w| now.saturating_duration_since(w) >= DENIAL_LOG_INTERVAL);
        if window_over {
            if st.over_budget > 0 {
                tracing::info!(
                    refusals = st.over_budget,
                    "refused tailnet peers not logged individually (denial log budget spent)"
                );
            }
            st.window_start = Some(now);
            st.lines_in_window = 0;
            st.over_budget = 0;
        }
        if st.lines_in_window >= DENIAL_LOG_GLOBAL_BUDGET {
            st.over_budget += 1;
            return false;
        }
        st.lines_in_window += 1;
        if st.seen.len() >= DENIAL_LOG_CAPACITY && !st.seen.contains_key(&ip) {
            st.seen
                .retain(|_, (last, _)| now.saturating_duration_since(*last) < DENIAL_LOG_INTERVAL);
        }
        if st.seen.len() < DENIAL_LOG_CAPACITY || st.seen.contains_key(&ip) {
            st.seen.insert(ip, (now, 0));
        }
        drop(st);
        let (login, node, tags) = match lookup {
            Some(Ok(p)) => (
                p.login_name.as_str(),
                p.node_name.as_str(),
                p.tags.join(","),
            ),
            _ => ("", "", String::new()),
        };
        tracing::info!(
            peer = %ip,
            login,
            node,
            tags,
            %reason,
            via,
            suppressed_since_last = suppressed,
            "refused tailnet peer (rate-limited per peer)"
        );
        true
    }
}

/// Answers "who is the peer at this IP?".
pub trait PeerIdentitySource: Send + Sync + 'static {
    /// Blocking lookup.
    fn lookup(&self, ip: IpAddr) -> PeerLookup;

    /// True if [`Self::lookup`] never blocks (an in-memory table), so the
    /// gate may answer on the event loop instead of in the background.
    fn is_immediate(&self) -> bool {
        false
    }
}

/// Production identity source: tsnet's WhoIs.
pub(crate) struct TsnetWhoIs(pub crate::transport::ghostbridge::WhoIsClient);

impl PeerIdentitySource for TsnetWhoIs {
    fn lookup(&self, ip: IpAddr) -> PeerLookup {
        self.0.whois(&ip.to_string())
    }
}

/// An in-memory identity table, for tests and harnesses that have no
/// tailnet. Every IP not in the table is [`WhoIsError::NotFound`] unless a
/// fallback identity is set.
#[derive(Debug, Default, Clone)]
#[cfg_attr(
    not(any(test, feature = "browserless-harness")),
    allow(
        dead_code,
        reason = "reached only by the unit tests, `harness_api` and `bench_api`"
    )
)]
pub(crate) struct StaticIdentities {
    pub by_ip: HashMap<IpAddr, PeerLookup>,
    pub fallback: Option<PeerIdentity>,
}

impl PeerIdentitySource for StaticIdentities {
    fn lookup(&self, ip: IpAddr) -> PeerLookup {
        match self.by_ip.get(&ip) {
            Some(r) => r.clone(),
            None => self.fallback.clone().ok_or(WhoIsError::NotFound),
        }
    }

    fn is_immediate(&self) -> bool {
        true
    }
}

/// Decisions remembered per peer IP.
#[derive(Debug, Default)]
pub(crate) struct DecisionCache {
    /// The decision, the lookup it came from (so a cached refusal can still
    /// be logged with the peer's login), and its expiry.
    entries: HashMap<IpAddr, (Decision, Option<PeerLookup>, Instant)>,
}

impl DecisionCache {
    /// The cached decision for `ip`, and the lookup behind it, if it has
    /// not expired at `now`.
    pub(crate) fn get(
        &mut self,
        ip: IpAddr,
        now: Instant,
    ) -> Option<(&Decision, Option<&PeerLookup>)> {
        if self.entries.get(&ip).is_some_and(|(_, _, exp)| now >= *exp) {
            self.entries.remove(&ip);
        }
        self.entries.get(&ip).map(|(d, l, _)| (d, l.as_ref()))
    }

    /// Remember `decision` for its TTL. Uncacheable decisions are dropped,
    /// and replace nothing. So is any decision once the cache is full of
    /// live entries: not caching is always safe, it only costs a lookup.
    pub(crate) fn insert(
        &mut self,
        ip: IpAddr,
        decision: Decision,
        lookup: Option<PeerLookup>,
        now: Instant,
    ) {
        let Some(ttl) = decision.ttl() else {
            return;
        };
        if self.entries.len() >= DECISION_CACHE_CAPACITY && !self.entries.contains_key(&ip) {
            self.entries.retain(|_, (_, _, exp)| now < *exp);
            if self.entries.len() >= DECISION_CACHE_CAPACITY {
                return;
            }
        }
        self.entries.insert(ip, (decision, lookup, now + ttl));
    }

    /// Forget what is remembered for `ip`, so the next decision looks the
    /// peer up again.
    pub(crate) fn invalidate(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// What a re-check of a live session's peer found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck {
    /// Still admitted, and as the node's owner (diagnostics stay allowed).
    Allowed,
    /// Still admitted, but only via `GHOSTFRAME_ALLOWED_USERS` (a listed
    /// user or tag): the session stays open and its diagnostics access ends.
    AllowedListed,
    /// The rule no longer admits the peer. The session is closed.
    Revoked,
    /// The lookup itself failed, which says nothing about the peer.
    /// [`SessionRechecker`] allows one retry before closing.
    LookupFailed,
    /// A background lookup was queued; the answer arrives later.
    Pending,
}

impl Recheck {
    /// Map a decision of [`AccessPolicy::decide`]. A peer that cannot be
    /// identified for lack of any identity source is revoked, not retried.
    pub fn from_decision(d: &Decision) -> Self {
        match d {
            Decision::Allow(AllowReason::Owner) => Self::Allowed,
            Decision::Allow(_) => Self::AllowedListed,
            Decision::Deny(DenyReason::LookupFailed(_)) => Self::LookupFailed,
            Decision::Deny(_) => Self::Revoked,
        }
    }

    /// Whether the peer stays admitted (as owner or listed).
    pub fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed | Self::AllowedListed)
    }

    /// Whether the peer is still the node's owner.
    pub fn is_owner(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

/// How often a live session's peer is checked again unless configured
/// otherwise (`GHOSTFRAME_ACCESS_RECHECK_SECS`).
pub(crate) const DEFAULT_RECHECK_INTERVAL: Duration = Duration::from_secs(60);
/// Smallest and largest accepted re-check interval, in seconds. Zero would
/// mean a lookup per loop turn; beyond a day is indistinguishable from never.
pub(crate) const MIN_RECHECK_SECS: u64 = 1;
pub(crate) const MAX_RECHECK_SECS: u64 = 24 * 60 * 60;
/// After a failed lookup, when to ask once more before giving up on a session.
pub(crate) const RECHECK_RETRY_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug)]
struct RecheckEntry {
    ip: IpAddr,
    next_at: Instant,
    /// The previous lookup failed (transport error, not a refusal).
    failed_once: bool,
}

/// When each live session's peer is next re-checked, and what to do with the
/// answer. Holds no policy of its own: every question goes to
/// [`PeerGate::recheck`], so the access rule and its cache are the ones the
/// listener uses for new connections.
///
/// `K` identifies a session (a `ConnectionHandle` in the bridge). Entries are
/// dropped by [`Self::sync`] when their session leaves the live set, and by
/// [`Self::forget`].
///
/// # Lookup errors
///
/// A refusal closes the session at once. A *failed lookup* (the tailnet
/// daemon did not answer) is not a refusal, and closing a working session on
/// one blip would be its own outage; but it is not an admission either. The
/// rule: the first failure schedules one retry after `RECHECK_RETRY_DELAY`,
/// a second consecutive failure closes the session (fail closed), and any
/// answer in between resets the count.
#[derive(Debug)]
pub(crate) struct SessionRechecker<K> {
    interval: Duration,
    entries: HashMap<K, RecheckEntry>,
}

impl<K: Copy + Eq + std::hash::Hash> SessionRechecker<K> {
    pub(crate) fn new(interval: Duration) -> Self {
        Self {
            interval,
            entries: HashMap::new(),
        }
    }

    /// Make the tracked set equal `live`: new sessions get their first
    /// re-check one interval from `now`, sessions no longer live are dropped.
    pub(crate) fn sync(&mut self, live: impl IntoIterator<Item = (K, IpAddr)>, now: Instant) {
        let live: HashMap<K, IpAddr> = live.into_iter().collect();
        self.entries.retain(|k, _| live.contains_key(k));
        for (k, ip) in live {
            self.track(k, ip, now);
        }
    }

    /// Start tracking one session, its first re-check one interval from
    /// `now`. A key already tracked for the same address keeps its schedule.
    pub(crate) fn track(&mut self, k: K, ip: IpAddr, now: Instant) {
        // A key whose address changed is a different session that reused
        // the key (quinn recycles connection handles): start it afresh.
        if self.entries.get(&k).is_some_and(|e| e.ip != ip) {
            self.entries.remove(&k);
        }
        self.entries.entry(k).or_insert(RecheckEntry {
            ip,
            next_at: now + self.interval,
            failed_once: false,
        });
    }

    pub(crate) fn forget(&mut self, k: &K) {
        self.entries.remove(k);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The earliest moment anything is due, for the event loop's wakeup.
    pub(crate) fn next_due(&self) -> Option<Instant> {
        self.entries.values().map(|e| e.next_at).min()
    }

    /// Re-check every session that is due. Returns the sessions to close.
    #[cfg(test)]
    pub(crate) fn run_due(&mut self, gate: &mut PeerGate, now: Instant) -> Vec<K> {
        self.run_due_observed(gate, now).0
    }

    /// [`Self::run_due`], also returning the outcome each due session's
    /// re-check reached (including the ones that stay open), so the caller
    /// can update owner admission when an owner is demoted to listed.
    pub(crate) fn run_due_observed(
        &mut self,
        gate: &mut PeerGate,
        now: Instant,
    ) -> (Vec<K>, Vec<(K, Recheck)>) {
        let due: Vec<K> = self
            .entries
            .iter()
            .filter(|(_, e)| e.next_at <= now)
            .map(|(k, _)| *k)
            .collect();
        let mut close = Vec::new();
        let mut outcomes = Vec::new();
        for k in due {
            let Some(ip) = self.entries.get(&k).map(|e| e.ip) else {
                continue;
            };
            match gate.recheck(ip, now) {
                Recheck::Pending => {
                    // The answer arrives through `apply`. Until then, do not
                    // ask again; if it never does, ask again next interval.
                    self.set_next(&k, now + self.interval);
                }
                outcome @ (Recheck::Allowed
                | Recheck::AllowedListed
                | Recheck::Revoked
                | Recheck::LookupFailed) => {
                    let closing = self.apply_outcome(&k, outcome, now);
                    outcomes.push((k, outcome));
                    if closing {
                        close.push(k);
                    }
                }
            }
        }
        (close, outcomes)
    }

    /// A background lookup for `ip` finished with `decision`. Applies to
    /// every tracked session at that address. Returns the sessions to close.
    pub(crate) fn apply(&mut self, ip: IpAddr, decision: &Decision, now: Instant) -> Vec<K> {
        let outcome = Recheck::from_decision(decision);
        let keys: Vec<K> = self
            .entries
            .iter()
            .filter(|(_, e)| e.ip == ip)
            .map(|(k, _)| *k)
            .collect();
        keys.into_iter()
            .filter(|k| self.apply_outcome(k, outcome, now))
            .collect()
    }

    fn set_next(&mut self, k: &K, at: Instant) {
        if let Some(e) = self.entries.get_mut(k) {
            e.next_at = at;
        }
    }

    /// Returns true when the session must be closed (and stops tracking it).
    fn apply_outcome(&mut self, k: &K, outcome: Recheck, now: Instant) -> bool {
        let Some(e) = self.entries.get_mut(k) else {
            return false;
        };
        match outcome {
            Recheck::Allowed | Recheck::AllowedListed => {
                e.failed_once = false;
                e.next_at = now + self.interval;
                false
            }
            Recheck::LookupFailed if !e.failed_once => {
                e.failed_once = true;
                e.next_at = now + RECHECK_RETRY_DELAY;
                false
            }
            Recheck::LookupFailed | Recheck::Revoked => {
                self.entries.remove(k);
                true
            }
            // Not answers; callers never pass them.
            Recheck::Pending => false,
        }
    }
}

/// What the gate says about a new connection from an IP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateCheck {
    Allow,
    Deny,
    /// A lookup is outstanding; the caller holds the connection until
    /// [`PeerGate::resolve`] is called for this IP.
    Pending,
    /// A lookup is needed but there is no room for it (or for holding the
    /// connection). The caller drops the Initial silently; nothing is
    /// cached and the client retransmits.
    Busy,
}

/// Admission state for the QUIC listener: the policy, an identity source,
/// the per-IP decision cache and the set of lookups in flight.
pub struct PeerGate {
    policy: Arc<AccessPolicy>,
    source: Option<Arc<dyn PeerIdentitySource>>,
    denials: Arc<DenialLog>,
    cache: DecisionCache,
    in_flight: HashSet<IpAddr>,
    requested: Vec<IpAddr>,
    /// Counts lookup starts and re-check invalidations, to order them.
    clock: u64,
    /// Per address, the `clock` value of its latest re-check. A lookup
    /// stamped at or before it began before the re-check invalidated the
    /// address, and cannot answer it. Entries expire after
    /// [`RECHECK_FLOOR_KEEP`], by when any such lookup has timed out.
    recheck_floor: HashMap<IpAddr, (u64, Instant)>,
}

/// How long a re-check's floor is remembered; longer than a lookup can run.
const RECHECK_FLOOR_KEEP: Duration = Duration::from_secs(30);

impl std::fmt::Debug for PeerGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerGate")
            .field("policy", &self.policy)
            .field("has_source", &self.source.is_some())
            .field("cached", &self.cache.len())
            .field("in_flight", &self.in_flight.len())
            .finish()
    }
}

impl PeerGate {
    /// A gate that refuses everyone: nothing can be identified. What a
    /// `QuicServer` starts with until an identity source is installed.
    pub fn deny_all() -> Self {
        Self {
            policy: Arc::new(AccessPolicy::from_parts(None, [], [])),
            source: None,
            denials: Arc::new(DenialLog::new()),
            cache: DecisionCache::default(),
            in_flight: HashSet::new(),
            requested: Vec::new(),
            clock: 0,
            recheck_floor: HashMap::new(),
        }
    }

    pub fn new(
        policy: Arc<AccessPolicy>,
        source: Arc<dyn PeerIdentitySource>,
        denials: Arc<DenialLog>,
    ) -> Self {
        Self {
            policy,
            source: Some(source),
            denials,
            cache: DecisionCache::default(),
            in_flight: HashSet::new(),
            requested: Vec::new(),
            clock: 0,
            recheck_floor: HashMap::new(),
        }
    }

    /// For tests and harnesses with no tailnet: every peer is a user, and
    /// that user owns this node. It still runs the real rule.
    #[cfg(any(test, feature = "browserless-harness"))]
    pub fn single_owner_for_tests() -> Self {
        let owner = PeerIdentity {
            user_id: 1,
            login_name: "owner@test".into(),
            node_name: "test-peer".into(),
            tags: vec![],
        };
        Self::new(
            Arc::new(AccessPolicy::new(&owner, &AccessConfig::default())),
            Arc::new(StaticIdentities {
                by_ip: HashMap::new(),
                fallback: Some(owner),
            }),
            Arc::new(DenialLog::new()),
        )
    }

    pub fn policy(&self) -> &Arc<AccessPolicy> {
        &self.policy
    }

    pub fn source(&self) -> Option<Arc<dyn PeerIdentitySource>> {
        self.source.clone()
    }

    /// Decide about a new connection from `ip`.
    ///
    /// `can_hold` says whether the caller has room to hold one more
    /// connection for `ip` while a lookup runs. Without it, a peer that
    /// must be looked up is `Busy` and no lookup is queued.
    pub fn check(&mut self, ip: IpAddr, now: Instant, can_hold: bool) -> GateCheck {
        self.check_detailed(ip, now, can_hold).0
    }

    /// [`Self::check`], also saying whether a `GateCheck::Allow` is as the
    /// node's owner (`AllowReason::Owner`) rather than a listed user/tag.
    /// `false` for every deny, pending and busy outcome.
    pub fn check_detailed(
        &mut self,
        ip: IpAddr,
        now: Instant,
        can_hold: bool,
    ) -> (GateCheck, bool) {
        if let Some((d, lookup)) = self.cache.get(ip, now) {
            return match d {
                Decision::Allow(reason) => (GateCheck::Allow, matches!(reason, AllowReason::Owner)),
                Decision::Deny(reason) => {
                    let (reason, lookup) = (reason.clone(), lookup.cloned());
                    self.denials
                        .record(now, ip, "quic", lookup.as_ref(), &reason);
                    (GateCheck::Deny, false)
                }
            };
        }
        let Some(source) = self.source.clone() else {
            self.denials
                .record(now, ip, "quic", None, &DenyReason::NoIdentitySource);
            return (GateCheck::Deny, false);
        };
        if source.is_immediate() {
            let lookup = source.lookup(ip);
            let decision = self.resolve_decision(ip, &lookup, now);
            let owner = matches!(decision, Decision::Allow(AllowReason::Owner));
            return if decision.is_allowed() {
                (GateCheck::Allow, owner)
            } else {
                (GateCheck::Deny, false)
            };
        }
        if !can_hold {
            return (GateCheck::Busy, false);
        }
        if self.in_flight.contains(&ip) {
            return (GateCheck::Pending, false);
        }
        if self.in_flight.len() >= MAX_LOOKUPS_IN_FLIGHT {
            return (GateCheck::Busy, false);
        }
        self.in_flight.insert(ip);
        self.requested.push(ip);
        (GateCheck::Pending, false)
    }

    /// Lookups to start, oldest first. Each IP appears once until resolved.
    pub fn take_requests(&mut self) -> Vec<IpAddr> {
        self.take_stamped_requests()
            .into_iter()
            .map(|(ip, _)| ip)
            .collect()
    }

    /// [`Self::take_requests`], each with the stamp of its start. Hand the
    /// stamp back to [`Self::is_stale`] with the answer.
    pub fn take_stamped_requests(&mut self) -> Vec<(IpAddr, u64)> {
        std::mem::take(&mut self.requested)
            .into_iter()
            .map(|ip| {
                self.clock += 1;
                (ip, self.clock)
            })
            .collect()
    }

    /// Whether an answer for `ip` from the lookup stamped `stamp` began
    /// before the latest re-check of `ip` and so must be discarded: it may
    /// predate a revocation. A fresh lookup is already on its way.
    pub fn is_stale(&self, ip: IpAddr, stamp: u64) -> bool {
        self.recheck_floor
            .get(&ip)
            .is_some_and(|(floor, _)| stamp <= *floor)
    }

    /// Whether a lookup for `ip` is outstanding.
    pub fn is_pending(&self, ip: IpAddr) -> bool {
        self.in_flight.contains(&ip)
    }

    /// Apply a finished lookup: decide, cache, log a refusal. Returns
    /// whether `ip` is admitted.
    pub fn resolve(&mut self, ip: IpAddr, lookup: &PeerLookup, now: Instant) -> bool {
        self.resolve_decision(ip, lookup, now).is_allowed()
    }

    /// [`Self::resolve`], returning the decision itself.
    pub fn resolve_decision(&mut self, ip: IpAddr, lookup: &PeerLookup, now: Instant) -> Decision {
        self.in_flight.remove(&ip);
        let decision = self.policy.decide(lookup);
        if let Decision::Deny(reason) = &decision {
            self.denials.record(now, ip, "quic", Some(lookup), reason);
        }
        self.cache
            .insert(ip, decision.clone(), Some(lookup.clone()), now);
        decision
    }

    /// Ask again whether an already-admitted peer at `ip` may stay.
    ///
    /// The same rule ([`AccessPolicy::decide`]) and the same cache as
    /// [`Self::check`]; the one difference is that the remembered decision for
    /// `ip` is dropped first, because a re-check that is answered from a
    /// 30 s-old admission would only measure the cache. A lookup that must run
    /// in the background is queued exactly like a new connection's
    /// ([`Self::take_requests`]) and its answer comes back through
    /// [`Self::resolve_decision`].
    pub fn recheck(&mut self, ip: IpAddr, now: Instant) -> Recheck {
        self.cache.invalidate(ip);
        let Some(source) = self.source.clone() else {
            // Nothing can say who this is any more: fail closed.
            self.denials
                .record(now, ip, "quic", None, &DenyReason::NoIdentitySource);
            return Recheck::Revoked;
        };
        if source.is_immediate() {
            let lookup = source.lookup(ip);
            return Recheck::from_decision(&self.resolve_decision(ip, &lookup, now));
        }
        // A re-check lookup is queued whatever the new-connection queue holds:
        // it is bounded by the live sessions, and a revocation must not be
        // starved by other peers filling `MAX_LOOKUPS_IN_FLIGHT`.
        self.clock += 1;
        self.recheck_floor
            .retain(|_, (_, at)| now.saturating_duration_since(*at) < RECHECK_FLOOR_KEEP);
        self.recheck_floor.insert(ip, (self.clock, now));
        // A lookup already in flight began before this invalidation (one
        // still waiting in `requested` has not begun and is fresh), so it
        // cannot answer; start another.
        if !self.requested.contains(&ip) {
            self.in_flight.insert(ip);
            self.requested.push(ip);
        }
        Recheck::Pending
    }
}

/// The web server's per-request check: same rule, same denial log, no
/// cache (Go does a fresh WhoIs per request).
pub(crate) fn authorize_web(
    policy: &AccessPolicy,
    denials: &DenialLog,
    now: Instant,
    peer_addr: &str,
    lookup: PeerLookup,
) -> bool {
    // Go hands over `r.RemoteAddr`, an `IP:port`. Anything else is refused.
    let Some(ip) = peer_addr
        .parse::<std::net::SocketAddr>()
        .map(|a| a.ip())
        .ok()
        .or_else(|| peer_addr.parse::<IpAddr>().ok())
    else {
        return false;
    };
    match policy.decide(&lookup) {
        Decision::Allow(_) => true,
        Decision::Deny(reason) => {
            denials.record(now, ip, "web", Some(&lookup), &reason);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(id: i64, login: &str) -> PeerIdentity {
        PeerIdentity {
            user_id: id,
            login_name: login.into(),
            node_name: format!("{login}-laptop"),
            tags: vec![],
        }
    }

    fn tagged(id: i64, tags: &[&str]) -> PeerIdentity {
        PeerIdentity {
            user_id: id,
            login_name: "tagged-devices".into(),
            node_name: "ci-box".into(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    fn access(logins: &[&str], tags: &[&str]) -> AccessConfig {
        AccessConfig {
            allowed_logins: logins.iter().map(|s| s.to_string()).collect(),
            allowed_tags: tags.iter().map(|s| s.to_string()).collect(),
            rejected: vec![],
            ..AccessConfig::default()
        }
    }

    const OWNER_ID: i64 = 100;

    fn owned_policy(logins: &[&str], tags: &[&str]) -> AccessPolicy {
        AccessPolicy::new(&user(OWNER_ID, "owner@example.com"), &access(logins, tags))
    }

    #[test]
    fn owner_is_admitted_by_default() {
        let p = owned_policy(&[], &[]);
        assert_eq!(
            p.decide(&Ok(user(OWNER_ID, "owner@example.com"))),
            Decision::Allow(AllowReason::Owner)
        );
    }

    #[test]
    fn another_user_is_refused_by_default() {
        let p = owned_policy(&[], &[]);
        assert_eq!(
            p.decide(&Ok(user(7, "mallory@example.com"))),
            Decision::Deny(DenyReason::UserNotAllowed)
        );
    }

    // The owner is matched by stable ID. A peer whose login name merely
    // reads like the owner's is someone else.
    #[test]
    fn owner_is_matched_by_user_id_not_login_name() {
        let p = owned_policy(&[], &[]);
        assert!(!p.decide(&Ok(user(7, "owner@example.com"))).is_allowed());
        assert!(
            p.decide(&Ok(user(OWNER_ID, "renamed@example.com")))
                .is_allowed()
        );
    }

    #[test]
    fn listed_user_is_admitted_and_the_owner_still_is() {
        let p = owned_policy(&["guest@example.com"], &[]);
        assert_eq!(
            p.decide(&Ok(user(8, "guest@example.com"))),
            Decision::Allow(AllowReason::ListedUser)
        );
        assert!(
            p.decide(&Ok(user(OWNER_ID, "owner@example.com")))
                .is_allowed()
        );
        assert!(!p.decide(&Ok(user(9, "other@example.com"))).is_allowed());
    }

    #[test]
    fn login_match_is_exact() {
        let p = owned_policy(&["guest@example.com"], &[]);
        assert!(!p.decide(&Ok(user(8, "Guest@example.com"))).is_allowed());
        assert!(!p.decide(&Ok(user(8, "guest@example.co"))).is_allowed());
    }

    #[test]
    fn listed_tag_admits_a_tagged_peer() {
        let p = owned_policy(&[], &["tag:ops"]);
        assert_eq!(
            p.decide(&Ok(tagged(5, &["tag:web", "tag:ops"]))),
            Decision::Allow(AllowReason::ListedTag("tag:ops".into()))
        );
        assert_eq!(
            p.decide(&Ok(tagged(5, &["tag:web"]))),
            Decision::Deny(DenyReason::TagsNotAllowed)
        );
    }

    // Tags replace the user. A tagged device whose (placeholder) user ID is
    // the owner's must not ride in as the owner, nor as a listed login.
    #[test]
    fn tagged_peer_never_passes_as_its_user() {
        let p = owned_policy(&["tagged-devices"], &[]);
        assert_eq!(
            p.decide(&Ok(tagged(OWNER_ID, &["tag:x"]))),
            Decision::Deny(DenyReason::TagsNotAllowed)
        );
    }

    #[test]
    fn tagged_node_with_no_list_admits_no_one() {
        let p = AccessPolicy::new(&tagged(1, &["tag:server"]), &AccessConfig::default());
        assert!(p.owner().is_none());
        assert!(p.admits_no_one());
        // Not even a peer of the user whose auth key tagged this node.
        assert!(!p.decide(&Ok(user(1, "keyowner@example.com"))).is_allowed());
        assert!(!p.decide(&Ok(tagged(1, &["tag:server"]))).is_allowed());
    }

    #[test]
    fn tagged_node_admits_only_what_is_listed() {
        let p = AccessPolicy::new(
            &tagged(1, &["tag:server"]),
            &access(&["alice@example.com"], &["tag:ci"]),
        );
        assert!(!p.admits_no_one());
        assert!(p.decide(&Ok(user(2, "alice@example.com"))).is_allowed());
        assert!(p.decide(&Ok(tagged(3, &["tag:ci"]))).is_allowed());
        assert!(!p.decide(&Ok(user(1, "keyowner@example.com"))).is_allowed());
    }

    #[test]
    fn lookup_errors_are_refused() {
        let p = owned_policy(&["guest@example.com"], &["tag:ops"]);
        assert_eq!(
            p.decide(&Err(WhoIsError::NotFound)),
            Decision::Deny(DenyReason::UnknownPeer)
        );
        assert!(matches!(
            p.decide(&Err(WhoIsError::Failed("timeout".into()))),
            Decision::Deny(DenyReason::LookupFailed(_))
        ));
    }

    // A lookup that came back with no user must not match an owner with no
    // user either: user_id 0 is "unknown", never an identity.
    #[test]
    fn zero_user_id_is_never_the_owner() {
        let p = AccessPolicy::new(&user(0, ""), &AccessConfig::default());
        assert!(p.owner().is_none());
        assert!(!p.decide(&Ok(user(0, ""))).is_allowed());
        let p = owned_policy(&[], &[]);
        assert!(!p.decide(&Ok(user(0, ""))).is_allowed());
    }

    #[test]
    fn allows_diagnostics_is_owner_only() {
        let p = owned_policy(&["guest@example.com"], &["tag:ops"]);
        let owner = Ok(user(OWNER_ID, "owner@example.com"));
        assert_eq!(
            p.decide(&owner),
            Decision::Allow(AllowReason::Owner),
            "ordinary session admission is unchanged"
        );
        assert!(p.allows_diagnostics(&owner));

        // Listed users and tags stay admitted to ordinary sessions, but
        // diagnostic access is never granted to them.
        let listed_user = Ok(user(8, "guest@example.com"));
        assert_eq!(
            p.decide(&listed_user),
            Decision::Allow(AllowReason::ListedUser)
        );
        assert!(!p.allows_diagnostics(&listed_user));

        let listed_tag = Ok(tagged(9, &["tag:ops"]));
        assert_eq!(
            p.decide(&listed_tag),
            Decision::Allow(AllowReason::ListedTag("tag:ops".into()))
        );
        assert!(!p.allows_diagnostics(&listed_tag));

        // Unknown peers, failed lookups, strangers, and a stranger whose
        // login merely reads like the owner's all fail closed.
        assert!(!p.allows_diagnostics(&Err(WhoIsError::NotFound)));
        assert!(!p.allows_diagnostics(&Err(WhoIsError::Failed("timeout".into()))));
        assert!(!p.allows_diagnostics(&Ok(user(7, "mallory@example.com"))));
        assert!(!p.allows_diagnostics(&Ok(user(7, "owner@example.com"))));
    }

    #[test]
    fn allows_diagnostics_fails_closed_for_a_tagged_or_ownerless_node() {
        let p = AccessPolicy::new(
            &tagged(1, &["tag:server"]),
            &access(&["alice@example.com"], &["tag:ci"]),
        );
        assert!(p.owner().is_none());
        let listed_user = Ok(user(2, "alice@example.com"));
        let listed_tag = Ok(tagged(3, &["tag:ci"]));
        assert!(p.decide(&listed_user).is_allowed());
        assert!(p.decide(&listed_tag).is_allowed());
        assert!(!p.allows_diagnostics(&listed_user));
        assert!(!p.allows_diagnostics(&listed_tag));
        assert!(!p.allows_diagnostics(&Ok(user(1, "keyowner@example.com"))));

        let no_owner = AccessPolicy::from_parts(
            None,
            ["alice@example.com".to_string()],
            ["tag:ops".to_string()],
        );
        assert!(!no_owner.allows_diagnostics(&listed_user));
        assert!(!no_owner.allows_diagnostics(&Ok(tagged(4, &["tag:ops"]))));
    }

    #[test]
    fn check_detailed_reports_owner_only_for_the_owner() {
        use std::sync::Mutex as StdMutex;
        struct Source(StdMutex<PeerLookup>);
        impl PeerIdentitySource for Source {
            fn lookup(&self, _: IpAddr) -> PeerLookup {
                self.0.lock().unwrap().clone()
            }
            fn is_immediate(&self) -> bool {
                true
            }
        }
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let t0 = Instant::now();
        for (answer, expect_owner) in [
            (Ok(user(OWNER_ID, "owner@example.com")), true),
            (Ok(user(8, "guest@example.com")), false),
            (Ok(tagged(9, &["tag:ops"])), false),
        ] {
            let src = Arc::new(Source(StdMutex::new(answer)));
            let mut g = PeerGate::new(
                Arc::new(owned_policy(&["guest@example.com"], &["tag:ops"])),
                src,
                Arc::new(DenialLog::new()),
            );
            assert_eq!(
                g.check_detailed(ip, t0, true),
                (GateCheck::Allow, expect_owner)
            );
        }
        let mut g = PeerGate::deny_all();
        assert_eq!(
            g.check_detailed(ip, t0, true),
            (GateCheck::Deny, false),
            "no identity source denies"
        );
    }

    #[test]
    fn recheck_distinguishes_listed_from_owner() {
        let t0 = Instant::now();
        let policy = AccessPolicy::from_parts(
            Some(Owner {
                user_id: OWNER_ID,
                login_name: "owner@example.com".into(),
            }),
            ["guest@example.com".to_string()],
            Vec::<String>::new(),
        );
        let src = Arc::new(Switch {
            answer: Mutex::new(Ok(user(OWNER_ID, "owner@example.com"))),
            immediate: true,
        });
        let mut gate = PeerGate::new(Arc::new(policy), src.clone(), Arc::new(DenialLog::new()));
        assert_eq!(gate.recheck(peer_ip(), t0), Recheck::Allowed);
        *src.answer.lock().unwrap() = Ok(user(8, "guest@example.com"));
        assert_eq!(gate.recheck(peer_ip(), t0), Recheck::AllowedListed);
        assert!(Recheck::AllowedListed.is_allowed());
        assert!(!Recheck::AllowedListed.is_owner());
        *src.answer.lock().unwrap() = Ok(user(7, "stranger@example.com"));
        assert_eq!(gate.recheck(peer_ip(), t0), Recheck::Revoked);
    }

    #[test]
    fn run_due_observed_reports_a_demoted_owner_as_listed() {
        let t0 = Instant::now();
        let src = Arc::new(Switch {
            answer: Mutex::new(Ok(user(OWNER_ID, "owner@example.com"))),
            immediate: true,
        });
        let policy = AccessPolicy::from_parts(
            Some(Owner {
                user_id: OWNER_ID,
                login_name: "owner@example.com".into(),
            }),
            ["guest@example.com".to_string()],
            Vec::<String>::new(),
        );
        let mut gate = PeerGate::new(Arc::new(policy), src.clone(), Arc::new(DenialLog::new()));
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        *src.answer.lock().unwrap() = Ok(user(8, "guest@example.com"));
        let (close, outcomes) = r.run_due_observed(&mut gate, t0 + IV);
        assert!(close.is_empty(), "a listed user stays connected");
        assert_eq!(outcomes, vec![(1, Recheck::AllowedListed)]);
    }

    #[test]
    fn empty_entries_match_nothing() {
        let p = AccessPolicy::from_parts(None, ["".to_string()], ["tag:".to_string()]);
        assert!(p.admits_no_one());
        assert!(!p.decide(&Ok(user(3, ""))).is_allowed());
    }

    // ---- cache and TTL ----

    #[test]
    fn cache_expires_allow_and_deny_on_their_own_ttls() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let ip2: IpAddr = "100.64.0.3".parse().unwrap();
        let mut c = DecisionCache::default();
        c.insert(ip, Decision::Allow(AllowReason::Owner), None, t0);
        c.insert(ip2, Decision::Deny(DenyReason::UserNotAllowed), None, t0);
        assert!(
            c.get(ip, t0 + ALLOW_TTL - Duration::from_millis(1))
                .is_some()
        );
        assert!(
            c.get(ip2, t0 + DENY_TTL - Duration::from_millis(1))
                .is_some()
        );
        assert!(c.get(ip2, t0 + DENY_TTL).is_none());
        assert!(c.get(ip, t0 + ALLOW_TTL).is_none());
        assert!(c.is_empty(), "expired entries are removed on lookup");
    }

    #[test]
    fn failed_lookups_are_not_cached() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let mut c = DecisionCache::default();
        c.insert(
            ip,
            Decision::Deny(DenyReason::LookupFailed("x".into())),
            None,
            t0,
        );
        assert!(c.get(ip, t0).is_none());
    }

    /// A source that counts its lookups, blocking-style (not immediate).
    struct Counting {
        answer: PeerLookup,
        calls: Mutex<u32>,
        immediate: bool,
    }

    impl PeerIdentitySource for Counting {
        fn lookup(&self, _: IpAddr) -> PeerLookup {
            *self.calls.lock().unwrap() += 1;
            self.answer.clone()
        }
        fn is_immediate(&self) -> bool {
            self.immediate
        }
    }

    fn gate(answer: PeerLookup, immediate: bool) -> (PeerGate, Arc<Counting>) {
        let src = Arc::new(Counting {
            answer,
            calls: Mutex::new(0),
            immediate,
        });
        let g = PeerGate::new(
            Arc::new(owned_policy(&[], &[])),
            src.clone(),
            Arc::new(DenialLog::new()),
        );
        (g, src)
    }

    #[test]
    fn background_gate_holds_then_resolves_once_per_ip() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let (mut g, _src) = gate(Ok(user(OWNER_ID, "o")), false);
        assert_eq!(g.check(ip, t0, true), GateCheck::Pending);
        assert_eq!(g.check(ip, t0, true), GateCheck::Pending);
        assert_eq!(g.take_requests(), vec![ip], "one lookup per IP in flight");
        assert!(g.take_requests().is_empty());
        assert!(g.is_pending(ip));
        assert!(g.resolve(ip, &Ok(user(OWNER_ID, "o")), t0));
        assert!(!g.is_pending(ip));
        assert_eq!(
            g.check(ip, t0 + Duration::from_secs(1), true),
            GateCheck::Allow
        );
        // After the TTL it asks again.
        assert_eq!(g.check(ip, t0 + ALLOW_TTL, true), GateCheck::Pending);
    }

    #[test]
    fn background_gate_caches_a_refusal() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let (mut g, _src) = gate(Ok(user(7, "m")), false);
        assert_eq!(g.check(ip, t0, true), GateCheck::Pending);
        assert!(!g.resolve(ip, &Ok(user(7, "m")), t0));
        assert_eq!(
            g.check(ip, t0 + Duration::from_secs(1), true),
            GateCheck::Deny
        );
        assert_eq!(g.check(ip, t0 + DENY_TTL, true), GateCheck::Pending);
    }

    #[test]
    fn a_failed_lookup_is_asked_again_next_time() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let (mut g, _src) = gate(Err(WhoIsError::Failed("x".into())), false);
        assert_eq!(g.check(ip, t0, true), GateCheck::Pending);
        g.take_requests();
        assert!(!g.resolve(ip, &Err(WhoIsError::Failed("x".into())), t0));
        assert_eq!(g.check(ip, t0, true), GateCheck::Pending);
        assert_eq!(g.take_requests(), vec![ip]);
    }

    #[test]
    fn immediate_gate_decides_inline_and_caches() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let (mut g, src) = gate(Ok(user(OWNER_ID, "o")), true);
        assert_eq!(g.check(ip, t0, true), GateCheck::Allow);
        assert_eq!(g.check(ip, t0, true), GateCheck::Allow);
        assert_eq!(
            *src.calls.lock().unwrap(),
            1,
            "the second check is a cache hit"
        );
        assert!(g.take_requests().is_empty());

        let (mut g, _) = gate(Err(WhoIsError::NotFound), true);
        assert_eq!(g.check(ip, t0, true), GateCheck::Deny);
    }

    #[test]
    fn deny_all_gate_refuses_everyone() {
        let mut g = PeerGate::deny_all();
        assert_eq!(
            g.check("100.64.0.2".parse().unwrap(), Instant::now(), true),
            GateCheck::Deny
        );
        assert!(g.take_requests().is_empty());
    }

    #[test]
    fn test_gate_admits_through_the_real_rule() {
        let mut g = PeerGate::single_owner_for_tests();
        assert_eq!(
            g.check("127.0.0.1".parse().unwrap(), Instant::now(), true),
            GateCheck::Allow
        );
        assert_eq!(
            g.policy().decide(&Ok(user(2, "someone-else"))),
            Decision::Deny(DenyReason::UserNotAllowed)
        );
    }

    // ---- denial log ----

    #[test]
    fn denial_log_is_rate_limited_per_peer() {
        let t0 = Instant::now();
        let a: IpAddr = "100.64.0.2".parse().unwrap();
        let b: IpAddr = "100.64.0.3".parse().unwrap();
        let log = DenialLog::new();
        let r = DenyReason::UserNotAllowed;
        assert!(log.record(t0, a, "quic", None, &r));
        assert!(!log.record(t0 + Duration::from_secs(1), a, "quic", None, &r));
        assert!(!log.record(t0 + Duration::from_secs(2), a, "web", None, &r));
        assert!(
            log.record(t0, b, "quic", None, &r),
            "another peer is logged"
        );
        assert!(log.record(t0 + DENIAL_LOG_INTERVAL, a, "quic", None, &r));
    }

    #[test]
    fn denial_log_stays_bounded() {
        let t0 = Instant::now();
        let log = DenialLog::new();
        for i in 0..(DENIAL_LOG_CAPACITY as u32 * 3) {
            let ip = IpAddr::from(std::net::Ipv4Addr::from(0x6440_0000 + i));
            log.record(t0, ip, "quic", None, &DenyReason::UnknownPeer);
        }
        assert!(log.state.lock().unwrap().seen.len() <= DENIAL_LOG_CAPACITY);
    }

    #[test]
    fn a_gate_with_no_room_to_hold_queues_no_lookup() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.2".parse().unwrap();
        let (mut g, _) = gate(Ok(user(OWNER_ID, "o")), false);
        assert_eq!(g.check(ip, t0, false), GateCheck::Busy);
        assert!(g.take_requests().is_empty());
        assert!(!g.is_pending(ip));
        // A cached decision needs no room.
        g.resolve(ip, &Ok(user(OWNER_ID, "o")), t0);
        assert_eq!(g.check(ip, t0, false), GateCheck::Allow);
    }

    // A peer sending from many addresses (a subnet router) cannot start
    // unbounded lookups.
    #[test]
    fn lookups_in_flight_are_capped() {
        let t0 = Instant::now();
        let (mut g, _) = gate(Ok(user(OWNER_ID, "o")), false);
        let ip = |i: u32| IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i));
        for i in 0..MAX_LOOKUPS_IN_FLIGHT as u32 {
            assert_eq!(g.check(ip(i), t0, true), GateCheck::Pending);
        }
        assert_eq!(g.check(ip(9999), t0, true), GateCheck::Busy);
        assert_eq!(g.take_requests().len(), MAX_LOOKUPS_IN_FLIGHT);
        // An IP already in flight is still Pending, not Busy.
        assert_eq!(g.check(ip(0), t0, true), GateCheck::Pending);
        // Resolving one frees a slot.
        g.resolve(ip(0), &Err(WhoIsError::NotFound), t0);
        assert_eq!(g.check(ip(9999), t0, true), GateCheck::Pending);
    }

    #[test]
    fn decision_cache_is_bounded() {
        let t0 = Instant::now();
        let mut c = DecisionCache::default();
        for i in 0..(DECISION_CACHE_CAPACITY as u32 + 100) {
            let ip = IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i));
            c.insert(ip, Decision::Deny(DenyReason::UnknownPeer), None, t0);
        }
        assert_eq!(c.len(), DECISION_CACHE_CAPACITY);
        // Once entries expire, room is made again.
        let late: IpAddr = "100.64.9.9".parse().unwrap();
        c.insert(
            late,
            Decision::Allow(AllowReason::Owner),
            None,
            t0 + DENY_TTL,
        );
        assert!(c.get(late, t0 + DENY_TTL).is_some());
    }

    // A cached refusal is still logged with who the peer was.
    #[test]
    fn cached_refusal_keeps_the_lookup() {
        let t0 = Instant::now();
        let ip: IpAddr = "100.64.0.9".parse().unwrap();
        let (mut g, _) = gate(Ok(user(7, "m")), false);
        g.check(ip, t0, true);
        g.resolve(ip, &Ok(user(7, "mallory@example.com")), t0);
        let (_, lookup) = g.cache.get(ip, t0).expect("cached");
        assert_eq!(
            lookup.unwrap().as_ref().unwrap().login_name,
            "mallory@example.com"
        );
    }

    #[test]
    fn denial_log_has_a_global_budget() {
        let t0 = Instant::now();
        let log = DenialLog::new();
        let logged = (0..(DENIAL_LOG_GLOBAL_BUDGET + 50))
            .filter(|i| {
                let ip = IpAddr::from(std::net::Ipv4Addr::from(0x0a00_0000 + i));
                log.record(t0, ip, "quic", None, &DenyReason::UnknownPeer)
            })
            .count();
        assert_eq!(logged, DENIAL_LOG_GLOBAL_BUDGET as usize);
        assert_eq!(log.state.lock().unwrap().over_budget, 50);
        // The next interval logs again (and summarises the overflow).
        let ip = IpAddr::from(std::net::Ipv4Addr::from(0x0b00_0000));
        assert!(log.record(
            t0 + DENIAL_LOG_INTERVAL,
            ip,
            "quic",
            None,
            &DenyReason::UnknownPeer
        ));
        assert_eq!(log.state.lock().unwrap().over_budget, 0);
    }

    // ---- web ----

    #[test]
    fn web_check_uses_the_same_rule() {
        let p = owned_policy(&[], &[]);
        let log = DenialLog::new();
        let now = Instant::now();
        assert!(authorize_web(
            &p,
            &log,
            now,
            "100.64.0.2:4433",
            Ok(user(OWNER_ID, "o"))
        ));
        assert!(!authorize_web(
            &p,
            &log,
            now,
            "100.64.0.2:4433",
            Ok(user(7, "m"))
        ));
        assert!(!authorize_web(
            &p,
            &log,
            now,
            "[fd7a::2]:1",
            Err(WhoIsError::NotFound)
        ));
        // An address that does not parse is refused even for the owner.
        assert!(!authorize_web(
            &p,
            &log,
            now,
            "garbage",
            Ok(user(OWNER_ID, "o"))
        ));
    }
    // ── Re-checking live sessions ─────────────────────────────────────────

    /// A source whose answer the test changes between re-checks.
    struct Switch {
        answer: Mutex<PeerLookup>,
        immediate: bool,
    }

    impl Switch {
        fn set(&self, a: PeerLookup) {
            *self.answer.lock().unwrap() = a;
        }
    }

    impl PeerIdentitySource for Switch {
        fn lookup(&self, _: IpAddr) -> PeerLookup {
            self.answer.lock().unwrap().clone()
        }
        fn is_immediate(&self) -> bool {
            self.immediate
        }
    }

    const IV: Duration = Duration::from_secs(60);

    fn switch_gate(immediate: bool) -> (PeerGate, Arc<Switch>) {
        let src = Arc::new(Switch {
            answer: Mutex::new(Ok(user(OWNER_ID, "owner@example.com"))),
            immediate,
        });
        let g = PeerGate::new(
            Arc::new(owned_policy(&[], &[])),
            src.clone(),
            Arc::new(DenialLog::new()),
        );
        (g, src)
    }

    fn peer_ip() -> IpAddr {
        "100.64.0.2".parse().unwrap()
    }

    fn stranger() -> PeerLookup {
        Ok(user(7, "stranger@example.com"))
    }

    fn failed() -> PeerLookup {
        Err(WhoIsError::Failed("tailscaled unreachable".into()))
    }

    #[test]
    fn allowed_then_revoked_is_closed_within_one_interval() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(true);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        assert_eq!(r.next_due(), Some(t0 + IV));

        // Not due yet: nothing asked, nothing closed.
        assert!(
            r.run_due(&mut gate, t0 + IV - Duration::from_secs(1))
                .is_empty()
        );
        // Due, and still allowed.
        assert!(r.run_due(&mut gate, t0 + IV).is_empty());
        assert_eq!(r.len(), 1);

        // Access is revoked. The cache still holds the admission just made,
        // which the re-check must not be answered from.
        let next = r.next_due().unwrap();
        assert_eq!(next, t0 + IV + IV);
        let cached_at = next - Duration::from_secs(5);
        assert!(gate.check(peer_ip(), cached_at, true) == GateCheck::Allow);
        assert!(
            cached_at + ALLOW_TTL > next,
            "the admission is still cached"
        );
        src.set(stranger());
        assert!(
            r.run_due(&mut gate, next - Duration::from_secs(1))
                .is_empty()
        );
        assert_eq!(r.run_due(&mut gate, next), vec![1]);
        assert!(r.is_empty(), "a closed session is no longer tracked");
    }

    #[test]
    fn still_allowed_stays_open_across_many_intervals() {
        let t0 = Instant::now();
        let (mut gate, _src) = switch_gate(true);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        for i in 1..=20u32 {
            assert!(r.run_due(&mut gate, t0 + IV * i).is_empty(), "interval {i}");
        }
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn unknown_peer_at_recheck_is_closed_at_once() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(true);
        src.set(Err(WhoIsError::NotFound));
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        assert_eq!(r.run_due(&mut gate, t0 + IV), vec![1]);
    }

    // A failed lookup is not a refusal: one retry, then fail closed.
    #[test]
    fn one_failed_lookup_is_retried_and_two_in_a_row_close() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(true);
        src.set(failed());
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);

        assert!(
            r.run_due(&mut gate, t0 + IV).is_empty(),
            "first failure spares it"
        );
        assert_eq!(r.next_due(), Some(t0 + IV + RECHECK_RETRY_DELAY));
        assert_eq!(r.run_due(&mut gate, t0 + IV + RECHECK_RETRY_DELAY), vec![1]);
    }

    #[test]
    fn a_failure_followed_by_an_answer_starts_the_count_again() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(true);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);

        src.set(failed());
        assert!(r.run_due(&mut gate, t0 + IV).is_empty());
        src.set(Ok(user(OWNER_ID, "owner@example.com")));
        let t1 = t0 + IV + RECHECK_RETRY_DELAY;
        assert!(r.run_due(&mut gate, t1).is_empty());
        assert_eq!(r.next_due(), Some(t1 + IV), "back on the normal cadence");
        // A new failure is a first failure again, not a second.
        src.set(failed());
        assert!(r.run_due(&mut gate, t1 + IV).is_empty());
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn background_lookup_is_queued_then_applied() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(false);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);

        // Due: the lookup is queued for a worker, nobody is closed, and the
        // loop is not asked to block.
        assert!(r.run_due(&mut gate, t0 + IV).is_empty());
        assert_eq!(gate.take_requests(), vec![peer_ip()]);
        assert!(gate.is_pending(peer_ip()));
        // Not asked again while the answer is outstanding.
        assert!(
            r.run_due(&mut gate, t0 + IV + Duration::from_secs(1))
                .is_empty()
        );
        assert!(gate.take_requests().is_empty());

        // The answer: still allowed.
        let d = gate.resolve_decision(peer_ip(), &src.lookup(peer_ip()), t0 + IV);
        assert!(r.apply(peer_ip(), &d, t0 + IV).is_empty());

        // Next interval it is revoked.
        let t1 = t0 + IV + IV;
        assert!(r.run_due(&mut gate, t1).is_empty());
        assert_eq!(gate.take_requests(), vec![peer_ip()]);
        src.set(stranger());
        let d = gate.resolve_decision(peer_ip(), &src.lookup(peer_ip()), t1);
        assert_eq!(r.apply(peer_ip(), &d, t1), vec![1]);
    }

    #[test]
    fn an_answer_for_one_address_does_not_touch_another() {
        let t0 = Instant::now();
        let other: IpAddr = "100.64.0.3".parse().unwrap();
        let (mut gate, _src) = switch_gate(false);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip()), (2u32, other)], t0);
        let d = gate.resolve_decision(peer_ip(), &stranger(), t0);
        assert_eq!(r.apply(peer_ip(), &d, t0), vec![1]);
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn sync_drops_sessions_that_are_gone_and_keeps_schedules() {
        let t0 = Instant::now();
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip()), (2u32, peer_ip())], t0);
        r.sync([(2u32, peer_ip())], t0 + Duration::from_secs(10));
        assert_eq!(r.len(), 1);
        // Session 2 keeps its original deadline, not a fresh one.
        assert_eq!(r.next_due(), Some(t0 + IV));
    }

    #[test]
    fn a_reused_key_for_another_address_starts_afresh() {
        let t0 = Instant::now();
        let other: IpAddr = "100.64.0.3".parse().unwrap();
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        let t1 = t0 + Duration::from_secs(50);
        r.sync([(1u32, other)], t1);
        assert_eq!(r.next_due(), Some(t1 + IV));
    }

    // A revoked session must not wait for the new-connection queue to drain:
    // other peers keeping it full used to leave the re-check `Busy` forever.
    #[test]
    fn recheck_is_queued_even_when_new_connection_lookups_are_saturated() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(false);
        let mut r = SessionRechecker::new(IV);
        r.sync([(1u32, peer_ip())], t0);
        for i in 0..MAX_LOOKUPS_IN_FLIGHT as u32 {
            let ip = IpAddr::from([100, 65, 0, i as u8 + 1]);
            assert_eq!(gate.check(ip, t0, true), GateCheck::Pending);
        }
        assert_eq!(
            gate.check("100.65.1.1".parse().unwrap(), t0, true),
            GateCheck::Busy,
            "the new-connection queue is full"
        );
        gate.take_requests();

        let due = t0 + IV;
        assert!(r.run_due(&mut gate, due).is_empty());
        let reqs = gate.take_stamped_requests();
        assert_eq!(reqs.len(), 1, "the re-check got its lookup");
        assert_eq!(reqs[0].0, peer_ip());
        assert_eq!(r.next_due(), Some(due + IV), "not retried in a second loop");

        src.set(stranger());
        assert!(!gate.is_stale(peer_ip(), reqs[0].1));
        let d = gate.resolve_decision(peer_ip(), &src.lookup(peer_ip()), due);
        assert_eq!(r.apply(peer_ip(), &d, due), vec![1]);
    }

    // The re-check queues are bounded by the sessions being checked.
    #[test]
    fn rechecks_queue_at_most_one_lookup_per_address() {
        let t0 = Instant::now();
        let (mut gate, _src) = switch_gate(false);
        for _ in 0..50 {
            assert_eq!(gate.recheck(peer_ip(), t0), Recheck::Pending);
        }
        assert_eq!(gate.take_requests(), vec![peer_ip()]);
    }

    // A lookup that was already running when access was revoked can answer
    // "allowed" from before the revocation. It must not extend the session.
    #[test]
    fn a_lookup_started_before_the_recheck_cannot_answer_it() {
        let t0 = Instant::now();
        let (mut gate, src) = switch_gate(false);
        // A new connection's lookup starts and is running.
        assert_eq!(gate.check(peer_ip(), t0, true), GateCheck::Pending);
        let old = gate.take_stamped_requests();
        assert_eq!(old.len(), 1);

        // The re-check comes due meanwhile: it must start its own lookup.
        assert_eq!(
            gate.recheck(peer_ip(), t0 + Duration::from_secs(1)),
            Recheck::Pending
        );
        let fresh = gate.take_stamped_requests();
        assert_eq!(fresh.len(), 1, "a fresh lookup is issued");
        assert!(gate.is_stale(peer_ip(), old[0].1), "the old one is stale");
        assert!(!gate.is_stale(peer_ip(), fresh[0].1));
        let _ = src;
    }

    // A lookup still waiting in the queue has not begun, so it is fresh.
    #[test]
    fn a_lookup_not_yet_started_answers_the_recheck() {
        let t0 = Instant::now();
        let (mut gate, _src) = switch_gate(false);
        assert_eq!(gate.check(peer_ip(), t0, true), GateCheck::Pending);
        assert_eq!(gate.recheck(peer_ip(), t0), Recheck::Pending);
        let reqs = gate.take_stamped_requests();
        assert_eq!(reqs.len(), 1);
        assert!(!gate.is_stale(peer_ip(), reqs[0].1));
    }

    #[test]
    fn recheck_floors_expire() {
        let t0 = Instant::now();
        let (mut gate, _src) = switch_gate(false);
        gate.recheck(peer_ip(), t0);
        let other: IpAddr = "100.64.0.9".parse().unwrap();
        gate.recheck(other, t0 + RECHECK_FLOOR_KEEP + Duration::from_secs(1));
        assert_eq!(gate.recheck_floor.len(), 1, "the old floor was pruned");
    }

    #[test]
    fn track_keeps_a_schedule_and_restarts_a_reused_key() {
        let t0 = Instant::now();
        let other: IpAddr = "100.64.0.3".parse().unwrap();
        let mut r = SessionRechecker::new(IV);
        r.track(1u32, peer_ip(), t0);
        assert_eq!(r.next_due(), Some(t0 + IV));
        // Tracked again at the same address: the schedule stays.
        r.track(1u32, peer_ip(), t0 + Duration::from_secs(10));
        assert_eq!(r.next_due(), Some(t0 + IV));
        // The key now names another address: a different session.
        let t1 = t0 + Duration::from_secs(20);
        r.track(1u32, other, t1);
        assert_eq!(r.next_due(), Some(t1 + IV));
        assert_eq!(r.len(), 1);
    }

    #[test]
    fn no_identity_source_revokes_rather_than_trusting_the_cache() {
        let t0 = Instant::now();
        let mut gate = PeerGate::deny_all();
        assert_eq!(gate.recheck(peer_ip(), t0), Recheck::Revoked);
    }
}
