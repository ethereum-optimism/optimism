//! Contains the settlement of a post-execution refund: the balance changes that move the fees
//! of the refunded gas back, and the result of the transaction with the refund.
use super::{OpBlockExecutionError, OpBlockExecutor};
use crate::{
    AsOpTx, L1BlockInfo, OpTxResult,
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, OPERATOR_FEE_RECIPIENT},
    post_exec::PostExecAdjustment,
};
use alloc::vec::Vec;
use alloy_consensus::Transaction;
use alloy_eips::Encodable2718;
use alloy_primitives::{Address, U256};
use evm2::{
    block::{BlockExecutionError, map_database_error},
    evm::PendingState,
};
use op_alloy_consensus::OpTxEnvelope;

impl<X: AsOpTx> OpBlockExecutor<'_, X> {
    /// Returns the balance changes that settle the refund of `refund` gas to the signed
    /// transaction `tx`, which is neither a deposit nor a post-exec transaction.
    ///
    /// The EVM charged the sender and paid the fee recipients for `evm_gas_used`. The settlement
    /// moves the fees of the refunded gas back, the operator fee with the parameters of
    /// [`Self::settlement_l1_block_info`] and the encoding of `tx`, even if the EVM input of the
    /// transaction had another encoding: one that pays no operator fee still has it moved back.
    pub(super) fn settlement_deltas(
        &mut self,
        tx: &OpTxEnvelope,
        evm_gas_used: u64,
        refund: u64,
    ) -> Result<PostExecAdjustment, BlockExecutionError> {
        if refund == 0 {
            return Ok(PostExecAdjustment::default());
        }

        let refund_gas = U256::from(refund);
        let basefee = self.evm.block().basefee;
        let effective_gas_price = U256::from(tx.effective_gas_price(Some(basefee.saturating_to())));
        // The beneficiary got the part of the gas price above the base fee, which is zero for a
        // transaction that pays exactly the base fee.
        let beneficiary_gas_price = effective_gas_price.saturating_sub(basefee);

        let spec = self.evm.config_spec_id();
        let encoded = tx.encoded_2718();
        let encoded = encoded.as_slice();
        let l1_block_info = self.settlement_l1_block_info()?;
        let operator_fee_balance_delta = l1_block_info
            .operator_fee_charge(encoded, U256::from(evm_gas_used), spec)
            .saturating_sub(l1_block_info.operator_fee_charge(
                encoded,
                U256::from(evm_gas_used.saturating_sub(refund)),
                spec,
            ));

        Ok(PostExecAdjustment {
            refund,
            sender_balance_delta: refund_gas
                .saturating_mul(effective_gas_price)
                .saturating_add(operator_fee_balance_delta),
            beneficiary_balance_delta: refund_gas.saturating_mul(beneficiary_gas_price),
            base_fee_balance_delta: refund_gas.saturating_mul(basefee),
            operator_fee_balance_delta,
            refund_events: Vec::new(),
        })
    }

    /// Returns the fee parameters that settle the refunds of the block: those that the `L1Block`
    /// contract holds after the transactions committed before the first refunded one, read when
    /// that one is settled and kept for the rest of the block.
    ///
    /// The EVM charges every transaction with the parameters that it read at the first
    /// transaction of a user, so a write to `L1Block` between that one and the first refunded
    /// one makes the settlement move back an operator fee of other parameters than the charged
    /// one. This is consensus: the executor of the proof program settles with the parameters of
    /// this read.
    fn settlement_l1_block_info(&mut self) -> Result<&L1BlockInfo, BlockExecutionError> {
        if self.settlement_l1_block_info.is_none() {
            let block_number = self.evm.block().number;
            let spec = self.evm.config_spec_id();
            let state = self.evm.state_mut();
            let info = L1BlockInfo::try_fetch(
                |slot| state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &slot),
                block_number,
                spec,
            )
            .map_err(map_database_error)?;
            self.settlement_l1_block_info = Some(info);
        }
        Ok(self.settlement_l1_block_info.as_ref().expect("read above"))
    }

    /// Applies the balance changes of `deltas` to the state changes `tx_state` of the
    /// transaction, in the order sender, beneficiary, base fee vault, operator fee vault.
    ///
    /// An account that the transaction destroyed stays destroyed and is not settled. One that
    /// the settlement leaves empty is deleted, like one that a transaction touched and left
    /// empty.
    ///
    /// Returns the settled accounts that the transaction created: writing an account to the
    /// transaction state drops that mark, which [`Self::commit_state`] makes up for.
    pub(super) fn settle(
        &mut self,
        tx_state: &mut PendingState,
        sender: Address,
        deltas: &PostExecAdjustment,
    ) -> Result<Vec<Address>, BlockExecutionError> {
        let beneficiary = self.evm.block().beneficiary;
        let mut created = Vec::new();
        for (address, delta, is_credit) in [
            (sender, deltas.sender_balance_delta, true),
            (beneficiary, deltas.beneficiary_balance_delta, false),
            (BASE_FEE_RECIPIENT, deltas.base_fee_balance_delta, false),
            (OPERATOR_FEE_RECIPIENT, deltas.operator_fee_balance_delta, false),
        ] {
            if delta.is_zero() {
                continue;
            }
            let (original, current) = match tx_state.account_changes_for(&address) {
                Some(changes) if changes.selfdestructed => continue,
                Some(changes) => {
                    if changes.created {
                        created.push(address);
                    }
                    (changes.original.cloned(), changes.current.cloned())
                }
                // Only a transaction that pays no fees leaves a fee recipient unloaded.
                None => {
                    let account =
                        self.evm.read_account_info(&address).map_err(map_database_error)?;
                    (account.clone(), account)
                }
            };
            let mut account = current.unwrap_or_default();
            account.balance = if is_credit {
                account.balance.saturating_add(delta)
            } else {
                account
                    .balance
                    .checked_sub(delta)
                    .ok_or(OpBlockExecutionError::PostExecSettlementUnderflow { address, delta })?
            };
            tx_state.insert_account(address, original, (!account.is_empty()).then_some(account));
        }
        Ok(created)
    }
}

/// Makes the result of the EVM that of a transaction with a post-execution refund: its
/// [`tx_gas_used`](evm2::TxResultExt::tx_gas_used) becomes the gas that the receipt accounts for,
/// and its operator fee the one that the operator fee vault keeps.
///
/// The refund applies after the EIP-7623 floor, which is part of the gas that the EVM used, and
/// may take the gas below the floor: lowering the gas spent and the floor alike keeps that order.
/// The EVM's own refund stays, so that it is not subtracted twice.
pub(super) const fn apply_refund_to_result(result: &mut OpTxResult, deltas: &PostExecAdjustment) {
    result.total_gas_spent = result.total_gas_spent.saturating_sub(deltas.refund);
    result.floor_gas = result.floor_gas.saturating_sub(deltas.refund);
    result.ext.post_exec_refund = deltas.refund;
    result.ext.operator_fee =
        result.ext.operator_fee.saturating_sub(deltas.operator_fee_balance_delta);
}
