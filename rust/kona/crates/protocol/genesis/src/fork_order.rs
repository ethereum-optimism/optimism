//! The order in which a rollup config schedules its mainline forks.

use crate::{HardForkConfig, RollupConfig};

/// The first fork that may not share a post-genesis activation time with its predecessor.
///
/// Sharing an activation block is not supported for any fork, but six registry chains activated
/// earlier pairs together before the rule was written down (Celo mainnet activated Holocene and
/// Isthmus in one block, five Sepolia chains earlier pairs). That history cannot change, so the
/// rule starts at Jovian, as it does in op-node.
const STRICT_ACTIVATION_ORDER_FROM: &str = "jovian";

/// A mainline fork scheduled out of order. Returned by [`RollupConfig::check_fork_order`].
///
/// The messages match op-node's, so an operator gets the same error from either node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ForkOrderError {
    /// A fork is scheduled but its predecessor is not.
    #[error("fork {fork} set (to {time}), but prior fork {prior} missing")]
    PriorForkMissing {
        /// The scheduled fork.
        fork: &'static str,
        /// The scheduled fork's activation time.
        time: u64,
        /// The unscheduled predecessor.
        prior: &'static str,
    },
    /// A fork activates before its predecessor.
    #[error("fork {fork} set to {time}, but prior fork {prior} has higher offset {prior_time}")]
    PriorForkLater {
        /// The fork that activates first.
        fork: &'static str,
        /// Its activation time.
        time: u64,
        /// Its predecessor.
        prior: &'static str,
        /// The predecessor's later activation time.
        prior_time: u64,
    },
    /// A fork shares its predecessor's activation time after genesis.
    #[error(
        "fork {fork} and prior fork {prior} both set to {time}, but activating multiple forks at the same time after genesis is not supported"
    )]
    SimultaneousActivation {
        /// The later fork.
        fork: &'static str,
        /// Its predecessor.
        prior: &'static str,
        /// The shared activation time.
        time: u64,
    },
}

impl RollupConfig {
    /// Checks that the mainline forks are scheduled in order, as op-node's `checkForkOrder` does: a
    /// fork may only be scheduled if its predecessor is, and must not activate before it. From
    /// Jovian on, a fork may share its predecessor's activation time only at or before genesis.
    ///
    /// Regolith is checked only when it is set. The superchain registry does not schedule it, and
    /// where op-node sets it to genesis for registry chains, kona leaves it unset, so requiring it
    /// would reject every registry chain. The optional Pectra blob schedule is not a mainline fork.
    pub fn check_fork_order(&self) -> Result<(), ForkOrderError> {
        // Destructured in full, so a new fork field does not compile until it is placed here.
        let HardForkConfig {
            regolith_time,
            canyon_time,
            delta_time,
            ecotone_time,
            fjord_time,
            granite_time,
            holocene_time,
            isthmus_time,
            jovian_time,
            karst_time,
            lagoon_time,
            // Not mainline forks.
            pectra_blob_schedule_time: _,
            keep_karst_upgrade_gas: _,
        } = self.hardforks;
        let mainline = [
            ("regolith", regolith_time),
            ("canyon", canyon_time),
            ("delta", delta_time),
            ("ecotone", ecotone_time),
            ("fjord", fjord_time),
            ("granite", granite_time),
            ("holocene", holocene_time),
            ("isthmus", isthmus_time),
            ("jovian", jovian_time),
            ("karst", karst_time),
            ("lagoon", lagoon_time),
        ];
        let mainline = if regolith_time.is_some() { &mainline[..] } else { &mainline[1..] };

        let mut strict = false;
        for (&(prior, prior_time), &(fork, time)) in mainline.iter().zip(&mainline[1..]) {
            strict |= fork == STRICT_ACTIVATION_ORDER_FROM;
            let Some(time) = time else { continue };
            let Some(prior_time) = prior_time else {
                return Err(ForkOrderError::PriorForkMissing { fork, time, prior });
            };
            if prior_time > time {
                return Err(ForkOrderError::PriorForkLater { fork, time, prior, prior_time });
            }
            if strict && prior_time == time && time > self.genesis.l2_time {
                return Err(ForkOrderError::SimultaneousActivation { fork, prior, time });
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ChainGenesis;
    use alloc::string::ToString;

    const GENESIS_TIME: u64 = 1_000;

    fn config(hardforks: HardForkConfig) -> RollupConfig {
        RollupConfig {
            genesis: ChainGenesis { l2_time: GENESIS_TIME, ..Default::default() },
            hardforks,
            ..Default::default()
        }
    }

    /// Every mainline fork, the first at `first` and each later one `step` seconds after its
    /// predecessor.
    fn every_fork(first: u64, step: u64) -> HardForkConfig {
        let time = |position: u64| Some(first + position * step);
        HardForkConfig {
            regolith_time: time(0),
            canyon_time: time(1),
            delta_time: time(2),
            ecotone_time: time(3),
            fjord_time: time(4),
            granite_time: time(5),
            holocene_time: time(6),
            isthmus_time: time(7),
            jovian_time: time(8),
            karst_time: time(9),
            lagoon_time: time(10),
            ..Default::default()
        }
    }

    #[test]
    fn forks_in_order_pass() {
        assert_eq!(config(every_fork(GENESIS_TIME + 1, 1)).check_fork_order(), Ok(()));
        assert_eq!(config(HardForkConfig::default()).check_fork_order(), Ok(()));
    }

    #[test]
    fn a_fork_without_its_predecessor_fails() {
        let err = config(HardForkConfig { ecotone_time: Some(1), ..Default::default() })
            .check_fork_order()
            .unwrap_err();
        assert_eq!(err.to_string(), "fork ecotone set (to 1), but prior fork delta missing");

        let err = config(HardForkConfig { karst_time: Some(1), ..Default::default() })
            .check_fork_order()
            .unwrap_err();
        assert_eq!(err.to_string(), "fork karst set (to 1), but prior fork jovian missing");
    }

    #[test]
    fn a_fork_before_its_predecessor_fails() {
        let hardforks =
            HardForkConfig { regolith_time: Some(2), canyon_time: Some(1), ..Default::default() };
        let err = config(hardforks).check_fork_order().unwrap_err();
        assert_eq!(
            err.to_string(),
            "fork canyon set to 1, but prior fork regolith has higher offset 2"
        );
    }

    /// Registry configs leave Regolith unset and schedule Canyon onwards.
    #[test]
    fn an_unset_regolith_is_not_required() {
        let hardforks = HardForkConfig { regolith_time: None, ..every_fork(GENESIS_TIME, 1) };
        assert_eq!(config(hardforks).check_fork_order(), Ok(()));
    }

    #[test]
    fn the_pectra_blob_schedule_is_not_ordered() {
        let hardforks = HardForkConfig {
            pectra_blob_schedule_time: Some(0),
            ..every_fork(GENESIS_TIME + 1, 1)
        };
        assert_eq!(config(hardforks).check_fork_order(), Ok(()));
    }

    #[test]
    fn forks_may_share_an_activation_time_at_or_before_genesis() {
        assert_eq!(config(every_fork(GENESIS_TIME, 0)).check_fork_order(), Ok(()));
        assert_eq!(config(every_fork(0, 0)).check_fork_order(), Ok(()));
    }

    #[test]
    fn forks_from_jovian_on_may_not_share_an_activation_time_after_genesis() {
        let activation = GENESIS_TIME + 2;
        let hardforks = HardForkConfig {
            karst_time: Some(activation),
            lagoon_time: Some(activation),
            ..every_fork(0, 0)
        };
        let err = config(hardforks).check_fork_order().unwrap_err();
        assert_eq!(
            err,
            ForkOrderError::SimultaneousActivation {
                fork: "lagoon",
                prior: "karst",
                time: activation
            }
        );
        assert_eq!(
            err.to_string(),
            "fork lagoon and prior fork karst both set to 1002, but activating multiple forks at the same time after genesis is not supported"
        );

        let hardforks = HardForkConfig {
            isthmus_time: Some(activation),
            jovian_time: Some(activation),
            karst_time: Some(activation + 2),
            lagoon_time: Some(activation + 4),
            ..every_fork(0, 0)
        };
        assert_eq!(
            config(hardforks).check_fork_order(),
            Err(ForkOrderError::SimultaneousActivation {
                fork: "jovian",
                prior: "isthmus",
                time: activation
            })
        );
    }

    /// Celo mainnet activated Holocene and Isthmus in one block, before the rule was written down.
    #[test]
    fn forks_before_jovian_may_share_an_activation_time_after_genesis() {
        let activation = GENESIS_TIME + 2;
        let hardforks = HardForkConfig {
            holocene_time: Some(activation),
            isthmus_time: Some(activation),
            jovian_time: Some(activation + 2),
            karst_time: Some(activation + 4),
            lagoon_time: Some(activation + 6),
            ..every_fork(0, 0)
        };
        assert_eq!(config(hardforks).check_fork_order(), Ok(()));
    }
}
