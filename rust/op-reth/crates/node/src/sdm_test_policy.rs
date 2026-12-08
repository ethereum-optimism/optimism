//! Deterministic SDM policy used by hidden, default-off testing controls.

use alloy_primitives::Address;
use evm2::{
    Inspector,
    interpreter::{Interpreter, Message, MessageResult},
};
use reth_optimism_evm::{
    OpRethEvmTypes, OpTxEnv, PostExecExecutedTx, PostExecTxContext, RefundObserver,
    RefundObserverFactory, RevertToCheckpointError,
};

/// A deterministic fixture policy that refunds one gas per committed normal transaction.
///
/// Deposits and the synthetic post-exec transaction receive no refund. For acceptance-test fault
/// injection only, the configured excessive-refund target receives `u64::MAX`; this exercises
/// producer containment of a faulty policy.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct FixedRefundPolicy {
    excessive_refund_target: Option<Address>,
    current_refund: u64,
}

impl FixedRefundPolicy {
    const fn new(excessive_refund_target: Option<Address>) -> Self {
        Self { excessive_refund_target, current_refund: 0 }
    }
}

/// Creates independent fixed-refund policies with the configured fault-injection target.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FixedRefundPolicyFactory {
    excessive_refund_target: Option<Address>,
}

impl FixedRefundPolicyFactory {
    /// Creates a fixed-refund policy factory.
    pub(crate) const fn new(excessive_refund_target: Option<Address>) -> Self {
        Self { excessive_refund_target }
    }

    /// Creates the policy of one block.
    const fn policy(&self) -> FixedRefundPolicy {
        FixedRefundPolicy::new(self.excessive_refund_target)
    }
}

impl RefundObserverFactory for FixedRefundPolicyFactory {
    fn create(&self) -> Box<dyn RefundObserver<OpTxEnv>> {
        Box::new(self.policy())
    }
}

impl Inspector<OpRethEvmTypes> for FixedRefundPolicy {
    fn call(
        &mut self,
        _interp: &mut Interpreter<'_, '_, OpRethEvmTypes>,
        message: &mut Message<OpRethEvmTypes>,
    ) -> Option<MessageResult<OpRethEvmTypes>> {
        if self.current_refund != 0 &&
            self.excessive_refund_target.is_some_and(|target| target == message.call_target)
        {
            self.current_refund = u64::MAX;
        }
        None
    }
}

impl RefundObserver<OpTxEnv> for FixedRefundPolicy {
    fn begin_tx(&mut self, ctx: PostExecTxContext) {
        self.current_refund = u64::from(ctx.kind.claims_refunds());
    }

    fn note_account_touch(&mut self, _address: Address) {}

    fn finish_tx(&mut self) -> PostExecExecutedTx {
        PostExecExecutedTx {
            refund_total: core::mem::take(&mut self.current_refund),
            refund_events: Vec::new(),
        }
    }

    fn checkpoint(&mut self) {}

    fn revert_to_checkpoint(&mut self) -> Result<(), RevertToCheckpointError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_optimism_evm::PostExecTxKind;

    #[test]
    fn fixed_policy_refunds_only_normal_transactions() {
        let mut policy = FixedRefundPolicy::default();
        for (kind, expected) in [
            (PostExecTxKind::Normal, 1),
            (PostExecTxKind::Deposit, 0),
            (PostExecTxKind::PostExec, 0),
        ] {
            policy.begin_tx(PostExecTxContext { tx_index: 3, kind });
            policy.note_account_touch(Address::ZERO);
            assert_eq!(policy.finish_tx().refund_total, expected);
        }
    }

    #[test]
    fn fixed_policy_factories_hold_independent_targets() {
        let first_target = Address::with_last_byte(1);
        let second_target = Address::with_last_byte(2);

        let first = FixedRefundPolicyFactory::new(Some(first_target)).policy();
        let second = FixedRefundPolicyFactory::new(Some(second_target)).policy();

        assert_eq!(first.excessive_refund_target, Some(first_target));
        assert_eq!(second.excessive_refund_target, Some(second_target));
    }
}
