//! How many peers the gossip driver keeps connected, as op-node's `--p2p.peers.lo`,
//! `--p2p.peers.hi` and `--p2p.peers.grace`.

use crate::InvalidPeerLimits;
use std::time::Duration;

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
}

impl Default for PeerLimits {
    fn default() -> Self {
        Self::DEFAULT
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
}
