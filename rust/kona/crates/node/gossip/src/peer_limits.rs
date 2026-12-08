//! How many peers the gossip driver keeps connected, as op-node's `--p2p.peers.lo`,
//! `--p2p.peers.hi` and `--p2p.peers.grace`.
//!
//! Only unprotected peers count: static peers and those protected through `opp2p_protectPeer`
//! are never counted and never closed. A peer is settled once it has been connected for `grace`.
//!
//! # Dialing
//!
//! The driver dials a peer discovery hands over while either holds:
//!
//! - it has fewer than `lo` peers, counting the dials in flight, so a burst of records just below
//!   `lo` doesn't start a dial for each;
//! - fewer than half of `lo`, rounded up, are peers it dialed, counting the dials in flight, so
//!   that peers dialing in can't fill `lo` and leave the node without peers of its own choosing.
//!
//! Static peers and `opp2p_connectPeer` dial whatever the count. A dial in flight ends within
//! libp2p's connection timeout, 10 s for the transports the builder makes, so a dial that hangs
//! doesn't hold a slot for long.
//!
//! # Inbound connections
//!
//! The gate refuses an inbound connection:
//!
//! - before its handshake, while `hi` handshakes are running, whatever the peer, which isn't known
//!   yet;
//! - after it, from an unprotected peer without an inbound connection open, while `hi` unprotected
//!   peers have one.
//!
//! So peers that dial in can't take more than `hi` slots, a stream of fresh ones included, which
//! the trim leaves alone while they are in grace. The node's own dials are never refused for it.
//!
//! # Trimming
//!
//! Once a minute, the driver trims:
//!
//! - With fewer than `hi` settled peers, nothing is closed.
//! - With `hi` or more, the lowest-ranked settled peers are closed until `lo` remain.
//! - Peers in grace neither count toward `hi` nor are closed, so a burst of new peers can keep the
//!   node above `hi` until they settle.
//!
//! The rank, lowest first, so first to close:
//!
//! 1. peers we didn't dial before peers we dialed, during their current connection, even if our
//!    connection was later closed as a duplicate;
//! 2. lower gossipsub score first;
//! 3. random, drawn afresh at each trim, so a peer can't pick an ID that always sorts last.
//!
//! # Differences from op-node
//!
//! - op-node counts protected peers toward `lo` and `hi`. With them outside, any number of
//!   protected peers leaves the band between `lo` and `hi` as it is.
//! - op-node dials while it has fewer than `lo` peers, without a share of peers it dialed: peers
//!   dialing in can fill `lo`, and with fewer than `hi` of them no trim makes room.
//! - op-node counts connections, not peers. Duplicates are closed within seconds anyway, and a peer
//!   with two connections shouldn't take two slots.
//! - op-node ranks by connection manager tags, which only mark peers discovery has seen, then by
//!   streams and direction. kona ranks peers it dialed first: a peer already connected inbound
//!   can't promote itself by starting a discovery session.
//!
//! Discovery hands over the record of any node that starts a session with ours, so a node that
//! isn't connected yet can still get itself dialed while a slot is free, and then counts as a peer
//! the node dialed. The gate limits the unprotected peers per subnet, those being dialed included,
//! see [`kona_peers::PeersPerSubnet`], so one host's records can only take so many slots. Dialing
//! verified records first is left to a later change.

use crate::InvalidPeerLimits;
use libp2p::PeerId;
use rand::seq::SliceRandom;
use std::{cmp::Ordering, time::Duration};
use tokio::time::Instant;

/// The low and high tides of the peer count, and how long a new peer is left alone.
///
/// Only unprotected peers count: static peers and those protected through `opp2p_protectPeer`
/// come on top, unlike in op-node.
///
/// Made only through [`Self::new`], which rejects the values op-node rejects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerLimits {
    /// The node dials discovered peers while it has fewer peers than this.
    lo: usize,
    /// The node closes peers once it has this many settled ones, until `lo` remain.
    hi: usize,
    /// How long a newly connected peer is neither counted toward `hi` nor closed.
    grace: Duration,
}

impl PeerLimits {
    /// op-node's defaults: 20, 30 and 30 s.
    pub const DEFAULT: Self = Self { lo: 20, hi: 30, grace: Duration::from_secs(30) };

    /// Returns the limits, unless `lo` or `hi` is 0 or `lo` is above `hi`, as op-node's
    /// `Config.Check` refuses. `lo == hi` is allowed.
    pub const fn new(lo: usize, hi: usize, grace: Duration) -> Result<Self, InvalidPeerLimits> {
        if lo == 0 || hi == 0 || lo > hi {
            return Err(InvalidPeerLimits { lo, hi });
        }
        Ok(Self { lo, hi, grace })
    }

    /// Returns the low tide.
    pub const fn lo(&self) -> usize {
        self.lo
    }

    /// Returns the high tide.
    pub const fn hi(&self) -> usize {
        self.hi
    }

    /// Returns the grace period of a new peer.
    pub const fn grace(&self) -> Duration {
        self.grace
    }

    /// Returns the fewest unprotected peers the node keeps among those it dialed: half of `lo`,
    /// rounded up, so at least one.
    ///
    /// Peers that dial in count toward `lo` too, so without this, `lo` of them would stop every
    /// dial, and with fewer than `hi` no trim would make room: the node would only have peers that
    /// chose it, which is how an eclipse attack starts. With it, at least half of `lo` are peers
    /// the node chose, which the trim also ranks above peers that dialed in.
    pub(crate) const fn min_dialed(&self) -> usize {
        self.lo.div_ceil(2)
    }

    /// Returns the most inbound handshakes the node runs at once, and the most unprotected peers
    /// with an inbound connection it lets in: `hi`.
    ///
    /// The trim keeps the node between `lo` and `hi` unprotected peers, so it has no use for more
    /// than `hi` that dialed in, or for more handshakes at once, and a cap bounds what a flood of
    /// connections costs, before any peer is known and after. It mustn't be below `lo`: every
    /// connection one node dials is another's inbound one, so if nodes let in fewer than they dial
    /// for, they couldn't all reach `lo`.
    pub(crate) const fn max_inbound(&self) -> usize {
        self.hi
    }

    /// Returns how many more unprotected peers the node dials from those discovery hands over,
    /// see the [module docs](self): enough to reach `lo` of them, and [`Self::min_dialed`] that
    /// it dialed. Its dials in flight count toward both, and each new dial does too, so the
    /// larger shortfall closes both. 0 when the node has enough peers.
    ///
    /// Protected peers don't count, so all three counts leave them out: the unprotected peers
    /// that are `connected`, how many of those it `dialed`, and how many unprotected peers that
    /// aren't connected it is `dialing`.
    pub(crate) const fn dials_wanted(
        &self,
        connected: usize,
        dialed: usize,
        dialing: usize,
    ) -> usize {
        let below_lo = self.lo.saturating_sub(connected + dialing);
        let below_min_dialed = self.min_dialed().saturating_sub(dialed + dialing);
        if below_lo > below_min_dialed { below_lo } else { below_min_dialed }
    }

    /// Returns the peers to close at a trim at `now`, lowest-ranked first, see the [module
    /// docs](self).
    pub(crate) fn peers_to_trim(
        &self,
        peers: impl IntoIterator<Item = TrimCandidate>,
        now: Instant,
    ) -> Vec<PeerId> {
        let mut settled: Vec<_> = peers
            .into_iter()
            .filter(|peer| {
                !peer.protected &&
                    now.saturating_duration_since(peer.first_established) >= self.grace
            })
            .collect();
        if settled.len() < self.hi {
            return Vec::new();
        }
        // A stable sort, so peers of equal rank keep the shuffled order.
        settled.shuffle(&mut rand::rng());
        settled.sort_by(TrimCandidate::rank);
        let excess = settled.len() - self.lo;
        settled.into_iter().take(excess).map(|peer| peer.peer_id).collect()
    }
}

impl Default for PeerLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// A connected peer, as a trim sees it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TrimCandidate {
    /// The peer.
    pub(crate) peer_id: PeerId,
    /// When its first open connection was established.
    pub(crate) first_established: Instant,
    /// Whether we dialed it during its current connection.
    pub(crate) dialed: bool,
    /// Whether it is protected.
    pub(crate) protected: bool,
    /// Its gossipsub score.
    pub(crate) score: f64,
}

impl TrimCandidate {
    /// Orders peers by rank, lowest first.
    fn rank(&self, other: &Self) -> Ordering {
        self.dialed.cmp(&other.dialed).then(self.score.total_cmp(&other.score))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    const GRACE: Duration = Duration::from_secs(30);

    #[rstest]
    #[case::lo_zero(0, 30)]
    #[case::hi_zero(20, 0)]
    #[case::both_zero(0, 0)]
    #[case::lo_above_hi(31, 30)]
    fn test_invalid_limits_are_rejected(#[case] lo: usize, #[case] hi: usize) {
        assert_eq!(PeerLimits::new(lo, hi, GRACE), Err(InvalidPeerLimits { lo, hi }));
    }

    #[rstest]
    #[case::defaults(20, 30)]
    #[case::lo_equals_hi(20, 20)]
    #[case::one(1, 1)]
    fn test_valid_limits_are_accepted(#[case] lo: usize, #[case] hi: usize) {
        let limits = PeerLimits::new(lo, hi, GRACE).expect("valid");
        assert_eq!((limits.lo(), limits.hi(), limits.grace()), (lo, hi, GRACE));
    }

    /// The defaults are op-node's, and pass the same check.
    #[test]
    fn test_defaults_are_valid() {
        assert_eq!(PeerLimits::new(20, 30, GRACE), Ok(PeerLimits::default()));
    }

    /// Half of `lo`, rounded up, so even at `lo` 1 the node keeps a peer it dialed.
    #[rstest]
    #[case::one(1, 1)]
    #[case::two(2, 1)]
    #[case::three(3, 2)]
    #[case::default(20, 10)]
    fn test_min_dialed_is_half_of_lo_rounded_up(#[case] lo: usize, #[case] min_dialed: usize) {
        let limits = PeerLimits::new(lo, 30, GRACE).expect("valid");
        assert_eq!(limits.min_dialed(), min_dialed);
    }

    /// At `lo` 1, the peer that dialed in fills `lo`, but the node still dials one of its own.
    #[test]
    fn test_dials_wanted_at_lo_one_keeps_a_dialed_peer() {
        let limits = PeerLimits::new(1, 30, GRACE).expect("valid");
        assert_eq!(limits.dials_wanted(1, 0, 0), 1);
        assert_eq!(limits.dials_wanted(2, 1, 0), 0);
    }

    /// At `lo` 20, the node dials up to `lo` peers, and up to 10 that it dialed, counting dials in
    /// flight toward both: the larger shortfall.
    #[rstest]
    #[case::none(0, 0, 0, 20)]
    #[case::below_lo(19, 19, 0, 1)]
    #[case::at_lo(20, 20, 0, 0)]
    #[case::at_lo_with_dials(15, 15, 5, 0)]
    #[case::above_lo(25, 25, 0, 0)]
    #[case::at_lo_all_inbound(20, 0, 0, 10)]
    #[case::at_lo_below_half_dialed(20, 9, 0, 1)]
    #[case::at_lo_half_dialed(20, 10, 0, 0)]
    #[case::at_lo_half_with_dials(20, 7, 3, 0)]
    #[case::below_lo_all_inbound(15, 0, 0, 10)]
    #[case::below_both(15, 2, 3, 5)]
    fn test_dials_wanted(
        #[case] connected: usize,
        #[case] dialed: usize,
        #[case] dialing: usize,
        #[case] wanted: usize,
    ) {
        assert_eq!(PeerLimits::default().dials_wanted(connected, dialed, dialing), wanted);
    }

    /// Kinds of connected peers, all inbound with a score of 0.
    #[derive(Debug, Clone, Copy)]
    enum Kind {
        Settled,
        InGrace,
        Protected,
    }

    /// `count` peers of `kind`, as a trim at `now` sees them.
    fn peers(count: usize, kind: Kind, now: Instant) -> Vec<TrimCandidate> {
        let first_established = match kind {
            Kind::InGrace => now - GRACE / 2,
            Kind::Settled | Kind::Protected => now - GRACE,
        };
        (0..count)
            .map(|_| TrimCandidate {
                peer_id: PeerId::random(),
                first_established,
                dialed: false,
                protected: matches!(kind, Kind::Protected),
                score: 0.0,
            })
            .collect()
    }

    /// How many peers a trim closes, at `lo` 20 and `hi` 30: down to `lo` once `hi` settled,
    /// unprotected peers are connected. Protected peers and peers in grace neither count nor are
    /// closed.
    #[rstest]
    #[case::below_hi(&[(29, Kind::Settled)], 0)]
    #[case::at_hi(&[(30, Kind::Settled)], 10)]
    #[case::above_hi(&[(35, Kind::Settled)], 15)]
    #[case::protected_below_hi(&[(40, Kind::Protected), (25, Kind::Settled)], 0)]
    #[case::protected_at_hi(&[(40, Kind::Protected), (30, Kind::Settled)], 10)]
    #[case::in_grace_below_hi(&[(25, Kind::Settled), (10, Kind::InGrace)], 0)]
    #[case::in_grace_at_hi(&[(30, Kind::Settled), (10, Kind::InGrace)], 10)]
    fn test_trim_closes_settled_peers_down_to_lo(
        #[case] connected: &[(usize, Kind)],
        #[case] closed: usize,
    ) {
        let limits = PeerLimits::default();
        let now = Instant::now();
        let peers: Vec<_> =
            connected.iter().flat_map(|(count, kind)| peers(*count, *kind, now)).collect();

        let trimmed = limits.peers_to_trim(peers.iter().copied(), now);

        assert_eq!(trimmed.len(), closed);
        for peer in peers.iter().filter(|peer| trimmed.contains(&peer.peer_id)) {
            assert!(!peer.protected, "closed a protected peer");
            assert!(now - peer.first_established >= GRACE, "closed a peer in grace");
        }
    }

    /// A peer that dialed in is closed before one we dialed, and among each, the lower score
    /// first, in whichever order the peers are given. All four are settled, so with `hi` 3 a trim
    /// closes `4 - lo` of them.
    #[rstest]
    #[case::one(3, 1)]
    #[case::two(2, 2)]
    #[case::three(1, 3)]
    fn test_trim_closes_the_lowest_ranked_first(
        #[case] lo: usize,
        #[case] closed: usize,
        #[values(false, true)] reversed: bool,
    ) {
        let now = Instant::now();
        let peer = |dialed, score| TrimCandidate {
            peer_id: PeerId::random(),
            first_established: now - GRACE,
            dialed,
            protected: false,
            score,
        };
        // Lowest rank first. A peer we dialed outranks one that dialed in, whatever its score.
        let ranked = [peer(false, -1.0), peer(false, 5.0), peer(true, -10.0), peer(true, 1.0)];
        let mut peers = ranked;
        if reversed {
            peers.reverse();
        }

        let trimmed = PeerLimits::new(lo, 3, GRACE).unwrap().peers_to_trim(peers, now);

        let expected: Vec<_> = ranked[..closed].iter().map(|peer| peer.peer_id).collect();
        assert_eq!(trimmed, expected);
    }
}
