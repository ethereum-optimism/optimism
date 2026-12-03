//! Contains helpers of the unit tests.
use alloy_op_hardforks::{ForkCondition, OpChainHardforks, OpHardfork};

/// Returns a chain on which every fork through `genesis` is active from genesis, each
/// `scheduled` fork activates at its timestamp, and every other fork never activates.
pub(crate) fn hardforks(genesis: OpHardfork, scheduled: &[(OpHardfork, u64)]) -> OpChainHardforks {
    OpChainHardforks::new(OpHardfork::VARIANTS.iter().map(|&fork| {
        let condition = if fork == OpHardfork::Bedrock {
            ForkCondition::Block(0)
        } else if fork <= genesis {
            ForkCondition::Timestamp(0)
        } else if let Some(&(_, timestamp)) = scheduled.iter().find(|(f, _)| *f == fork) {
            ForkCondition::Timestamp(timestamp)
        } else {
            ForkCondition::Never
        };
        (fork, condition)
    }))
}
