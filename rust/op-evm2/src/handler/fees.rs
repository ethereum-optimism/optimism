//! The OP Stack fees of the Ethereum transaction types.
use crate::{
    AsOpTx, L1BlockInfo, OpEvm, OpEvmTypes, OpTxResult,
    constants::{BASE_FEE_RECIPIENT, L1_BLOCK_CONTRACT, L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
};
use alloy_consensus::Transaction;
use alloy_primitives::{Address, U256};
use evm2::{
    EvmFeatures,
    ethereum::finalize_gas,
    handler::{GasSettlement, TxHandlerHooks},
    registry::{HandlerError, HandlerResult},
};

/// The error of a transaction whose payment is too large to compute: its gas limit times its gas
/// price does not fit in 128 bits, or that product plus its value does not fit in 256 bits. The
/// gas price is the fee cap of the transaction, or without the balance check the price that the
/// transaction pays.
///
/// A transaction handler returns it as a [`HandlerError::External`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("overflow payment in transaction")]
pub struct PaymentOverflow;

/// The hooks that add the OP Stack fees to the Ethereum transaction handlers.
///
/// On top of the Ethereum gas fee a transaction pays the L1 data fee and, from Isthmus, the
/// operator fee, both functions of its EIP-2718 encoding ([`OpTx::encoded`](crate::OpTx::encoded)).
/// The base fee is not burned: it goes to the base fee vault.
#[derive(Clone, Copy, Debug, Default)]
pub struct OpTxHandlerHooks;

impl<X: AsOpTx> TxHandlerHooks<OpEvmTypes<X>> for OpTxHandlerHooks {
    /// UPSTREAM-MIRROR(override): evm2@rev:66687c1
    /// `evm2::handler::TxHandlerHooks::before_execution`
    ///
    /// UPSTREAM-MIRROR(copy): evm2@rev:66687c1 `evm2::ethereum::charge_upfront`
    ///
    /// UPSTREAM-MIRROR(copy): evm2@rev:66687c1 `evm2::ethereum::validate_sender_and_bump_nonce`
    ///
    /// Charges the gas fee like `charge_upfront`, after the L1 data fee and the operator fee for
    /// the gas limit. `validate_sender_and_bump_nonce` has already checked the sender's balance
    /// against the gas fee and the value alone, or topped it up to them: this starts again from
    /// the balance before the transaction, so that the check covers the OP fees and the top-up
    /// only covers the value. The top-up does not depend on the top-up feature: without the
    /// balance check a sender that is charged fees is topped up, and one that is not keeps its
    /// balance. Unlike upstream, which computes in 256 bits, a sender that is charged fees
    /// cannot make a payment that [`PaymentOverflow`] describes. Re-check both upstream bodies,
    /// and that the handlers still run this hook after sender validation with the effective gas
    /// fee as `upfront_fee`.
    fn before_execution(
        host: &mut OpEvm<'_, X>,
        envelope: &X,
        caller: Address,
        upfront_fee: U256,
    ) -> HandlerResult<()> {
        let envelope = envelope.op_tx();
        let spec = host.config_spec_id();
        let block_number = host.block().number;
        if host.ext().l1_block_info.l2_block != Some(block_number) {
            let state = host.state_mut();
            // An untracked read keeps the `L1Block` slots out of the transaction's warm set and
            // out of its state, which access lists are built from.
            let info = L1BlockInfo::try_fetch(
                |slot| state.storage_slot_untracked(&L1_BLOCK_CONTRACT, &slot),
                block_number,
                spec,
            )?;
            host.ext_mut().l1_block_info = info;
        }

        let info = &host.ext().l1_block_info;
        let l1_cost = info.calculate_tx_l1_cost(&envelope.encoded, spec);
        let operator_fee =
            info.operator_fee_charge(&envelope.encoded, U256::from(envelope.gas_limit()), spec);
        let op_fees = l1_cost.saturating_add(operator_fee);
        host.ext_mut().tx_l1_cost = l1_cost;

        let has_fee_charge = host.feature(EvmFeatures::FEE_CHARGE);
        let has_balance_check = host.feature(EvmFeatures::BALANCE_CHECK);
        let value = envelope.value();
        let max_gas_fee = U256::from(envelope.gas_limit()) * U256::from(envelope.max_fee_per_gas());

        let mut account = host.state_mut().account(&caller)?;
        let original = account.original().map_or(U256::ZERO, |info| info.balance);
        if !has_fee_charge {
            account.set_balance(original);
            return Ok(());
        }
        // The OP fees must be covered even when the balance check is off.
        let Some(balance) = original.checked_sub(op_fees) else {
            return Err(HandlerError::InsufficientFunds { fee: op_fees, balance: original });
        };
        // The gas fee that the sender must be able to pay.
        let gas_fee = if has_balance_check { max_gas_fee } else { upfront_fee };
        let payment = gas_fee
            .checked_add(value)
            .filter(|_| gas_fee <= U256::from(u128::MAX))
            .ok_or_else(|| HandlerError::external(PaymentOverflow))?;
        if has_balance_check && balance < payment {
            let fee = payment.saturating_add(op_fees);
            return Err(HandlerError::InsufficientFunds { fee, balance: original });
        }
        let mut balance = balance.saturating_sub(upfront_fee);
        if !has_balance_check {
            balance = balance.max(value);
        }
        account.set_balance(balance);
        Ok(())
    }

    /// UPSTREAM-MIRROR(override): evm2@rev:66687c1
    /// `evm2::handler::TxHandlerHooks::settle_transaction`
    ///
    /// UPSTREAM-MIRROR(copy): evm2@rev:66687c1 `evm2::ethereum::default_settle_gas`
    ///
    /// Refunds the caller and rewards the beneficiary like `default_settle_gas`, adding the
    /// operator fee refund to the caller's, and then credits the three fee vaults. Re-check the
    /// upstream body and the gas that `TxResult::tx_gas_used` reports.
    fn settle_transaction(
        host: &mut OpEvm<'_, X>,
        envelope: &X,
        settlement: GasSettlement<OpEvmTypes<X>>,
    ) -> HandlerResult<OpTxResult> {
        let envelope = envelope.op_tx();
        let caller = settlement.caller;
        let gas_price = settlement.gas_price;
        let gas_limit = settlement.gas_limit;
        let mut result = finalize_gas(host, settlement)?;
        let gas_used = result.tx_gas_used();

        let spec = host.config_spec_id();
        let basefee = host.block().basefee;
        let beneficiary = host.block().beneficiary;
        let l1_cost = host.ext().tx_l1_cost;
        let info = &host.ext().l1_block_info;
        let operator_fee = info.operator_fee_charge(&envelope.encoded, U256::from(gas_used), spec);
        let operator_fee_refund = info.operator_fee_refund(gas_limit, gas_used, spec);

        if host.feature(EvmFeatures::FEE_CHARGE) {
            let gas_refund = U256::from(gas_limit.saturating_sub(gas_used)) * gas_price;
            credit(host, &caller, gas_refund.saturating_add(operator_fee_refund))?;
            // Every OP fork is past London: the beneficiary gets the tip only.
            let tip = gas_price.saturating_sub(basefee);
            credit(host, &beneficiary, U256::from(gas_used) * tip)?;
        }

        // The vaults are credited even when the fee charge is off.
        let base_fee = basefee.saturating_mul(U256::from(gas_used));
        for (vault, amount) in [
            (L1_FEE_RECIPIENT, l1_cost),
            (BASE_FEE_RECIPIENT, base_fee),
            (OPERATOR_FEE_RECIPIENT, operator_fee),
        ] {
            credit(host, &vault, amount)?;
        }

        result.ext.l1_fee = l1_cost;
        result.ext.operator_fee = operator_fee;
        Ok(result)
    }
}

/// Adds `amount` to the balance of `address` and touches the account. A credit that would
/// overflow the balance is dropped.
fn credit<X: AsOpTx>(
    host: &mut OpEvm<'_, X>,
    address: &Address,
    amount: U256,
) -> HandlerResult<()> {
    let mut account = host.state_mut().account(address)?;
    match account.balance().checked_add(amount) {
        Some(balance) if !amount.is_zero() => account.set_balance(balance),
        // Writing the balance of an account that does not exist would create it as an empty
        // account, which the end of the transaction deletes: a deletion of an account that the
        // transaction does not change.
        _ => account.touch(),
    }
    Ok(())
}
