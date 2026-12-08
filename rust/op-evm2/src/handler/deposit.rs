//! The handler of deposit transactions.
use crate::{
    AsOpTx, DepositFailure, OpEvm, OpEvmTypes, OpSpecId, OpTxResult, result::OpTxResultExt,
};
use alloy_primitives::{Address, U256};
use evm2::{
    EvmFeatures,
    env::TxEnvExt,
    ethereum::{
        execute_initial_frame, finalize_gas, intrinsic_and_floor_gas, prepare_initial_frame,
        validate_floor_gas, validate_intrinsic_gas, warm_base_accounts,
    },
    evm::StateCheckpoint,
    handler::GasSettlement,
    interpreter::{GasTracker, InstrStop},
    registry::{HandlerResult, TxRequest},
};
use op_alloy_consensus::TxDeposit;

/// What [`prepare`] found out about a deposit.
#[derive(Clone, Debug)]
pub(super) enum Prepared {
    /// The deposit executes. The sender has the mint, and the nonce bump of a call.
    Valid {
        /// The state before the deposit changed it.
        start: StateCheckpoint,
        /// The sender's nonce before the deposit.
        sender_nonce: u64,
        /// The gas limit of the deposit less its intrinsic gas.
        execution_gas_limit: u64,
        floor_gas: u64,
    },
    /// The deposit fails without execution. No state has changed.
    Failed(DepositFailure),
}

/// Validates a deposit and applies its mint.
///
/// A deposit is exempt from every check of an Ethereum transaction on its sender, fees, chain
/// ID, init code size and gas limit caps: the L1 has already included it and constrains its
/// size. A deposit that cannot execute is not an error but a failed deposit.
///
/// <https://specs.optimism.io/protocol/deposits.html#execution>
///
/// UPSTREAM-MIRROR(copy): evm2@rev:66687c1 `evm2::ethereum::legacy::prepare_with_hooks`
///
/// Keeps the upstream steps that still apply to a deposit, in their order: intrinsic and floor
/// gas, sender warm-up and nonce bump, base account warm-up. It leaves out the init code size
/// limit and the gas limit caps, including the cap on the execution gas that EIP-8037 adds. A
/// step added upstream needs a decision here.
pub(super) fn prepare<X: AsOpTx>(
    req: &mut TxRequest<'_, '_, OpEvmTypes<X>, TxDeposit>,
) -> HandlerResult<Prepared> {
    let caller = req.tx.signer();
    let tx = req.tx.inner();
    let host = &mut *req.host;

    if tx.is_system_transaction && is_regolith(host) {
        return Ok(Prepared::Failed(DepositFailure::SystemTxPostRegolith));
    }
    let (intrinsic, floor_gas) =
        intrinsic_and_floor_gas(host.version(), caller, tx.to, &tx.input, 0, 0, tx.value);
    if validate_intrinsic_gas(tx.gas_limit, intrinsic, 0).is_err() ||
        validate_floor_gas(tx.gas_limit, floor_gas).is_err()
    {
        return Ok(Prepared::Failed(DepositFailure::GasLimitTooLow));
    }

    let start = host.state().checkpoint();
    // Like the top-up of any other sender, this one does not depend on the top-up feature.
    let tops_up_balance = !host.feature(EvmFeatures::BALANCE_CHECK);
    let sender_nonce = {
        let mut sender = host.state_mut().account(&caller)?;
        let mut balance = sender.balance().saturating_add(tx.mint);
        if tops_up_balance {
            balance = balance.max(tx.value);
        }
        if balance == sender.balance() {
            // Writing the balance of a sender that does not exist would create it as an empty
            // account. Without a nonce bump the end of the transaction deletes it: a deletion of
            // an account that the deposit does not change.
            sender.touch();
        } else {
            sender.set_balance(balance);
        }
        sender.warm();
        let nonce = sender.nonce();
        // A contract creation bumps the nonce only once the sender is known to fund the value.
        if tx.to.is_call() || balance >= tx.value {
            sender.bump_nonce();
        }
        nonce
    };
    warm_base_accounts(host, tx.to);

    // The intrinsic gas check above leaves the gas limit at least the intrinsic gas.
    let execution_gas_limit = tx.gas_limit - intrinsic;
    Ok(Prepared::Valid { start, sender_nonce, execution_gas_limit, floor_gas })
}

/// Executes a deposit that [`prepare`] has prepared.
///
/// UPSTREAM-MIRROR(copy): evm2@rev:66687c1 `evm2::ethereum::legacy::execute_prepared`
///
/// Differs in the gas budget, which ignores the transaction gas limit cap, and in the settlement,
/// which moves no fees and applies the deposit gas rules. Re-check the frame preparation and
/// execution calls and the fields of `TxEnvExt` and `GasSettlement`.
pub(super) fn execute<X: AsOpTx>(
    req: TxRequest<'_, '_, OpEvmTypes<X>, TxDeposit>,
    prepared: Prepared,
) -> HandlerResult<OpTxResult> {
    let caller = req.tx.signer();
    let tx = req.tx.inner();
    let host = req.host;

    *host.tx_env_mut() = TxEnvExt {
        origin: caller,
        gas_price: U256::ZERO,
        chain_id: U256::from(host.version().chain_id),
        ..TxEnvExt::default()
    };
    let (start, sender_nonce, execution_gas_limit, floor_gas) = match prepared {
        Prepared::Valid { start, sender_nonce, execution_gas_limit, floor_gas } => {
            (start, sender_nonce, execution_gas_limit, floor_gas)
        }
        Prepared::Failed(failure) => {
            return failed_deposit(host, caller, tx, failure, InstrStop::OutOfGas);
        }
    };

    // A deposit is exempt from the transaction gas limit cap of EIP-7825:
    // <https://specs.optimism.io/protocol/karst/overview.html#execution-layer>
    let mut tx_gas = GasTracker::new(execution_gas_limit);
    let frame =
        prepare_initial_frame(host, caller, sender_nonce, tx.to, &tx.input, tx.value, &mut tx_gas)?;
    let result = execute_initial_frame(host, frame, &mut tx_gas, execution_gas_limit, 0)?;

    let is_regolith = is_regolith(host);
    // Every unsuccessful end other than the REVERT opcode is a halt, including the ends before
    // the frame ran, such as a sender that cannot fund the value.
    if is_regolith && !result.is_success() && result.stop != InstrStop::Revert {
        // The deposit is reverted like a frame is, so that what outlasts the revert of a frame
        // outlasts a failed deposit: the touch of the RIPEMD-160 precompile, which deletes an
        // empty account at its address, and the record of the accounts and slots that were read.
        let features = host.version().features;
        host.state_mut().rollback(start, features);
        return failed_deposit(host, caller, tx, DepositFailure::Halted, result.stop);
    }

    let mut result = finalize_gas(
        host,
        GasSettlement {
            caller,
            gas_price: U256::ZERO,
            gas_limit: tx.gas_limit,
            floor_gas,
            initial_state_gas: 0,
            state_refund: 0,
            result,
        },
    )?;
    // Before Regolith a deposit reports its whole gas limit as used and gets no refund, and a
    // successful system transaction reports no gas.
    if !is_regolith {
        result.refunded = 0;
        result.total_gas_spent =
            if tx.is_system_transaction && result.status { 0 } else { tx.gas_limit };
    }
    result.ext.deposit_nonce = Some(sender_nonce);
    Ok(result)
}

/// Ends a deposit as a failed deposit: applies the mint and bumps the sender's nonce, on a state
/// that holds no change of the deposit, so that the nonce it reports is the sender's nonce before
/// the deposit.
///
/// <https://specs.optimism.io/protocol/deposits.html#execution>
fn failed_deposit<X: AsOpTx>(
    host: &mut OpEvm<'_, X>,
    caller: Address,
    tx: &TxDeposit,
    failure: DepositFailure,
    stop: InstrStop,
) -> HandlerResult<OpTxResult> {
    // Before Regolith a system transaction reports no gas.
    let gas_used = if is_regolith(host) || !tx.is_system_transaction { tx.gas_limit } else { 0 };

    let mut sender = host.state_mut().account(&caller)?;
    let deposit_nonce = sender.nonce();
    sender.bump_nonce();
    let balance = sender.balance().saturating_add(tx.mint);
    sender.set_balance(balance);
    Ok(OpTxResult {
        status: false,
        total_gas_spent: gas_used,
        stop,
        ext: OpTxResultExt {
            failed_deposit: Some(failure),
            deposit_nonce: Some(deposit_nonce),
            ..Default::default()
        },
        ..Default::default()
    })
}

const fn is_regolith<X: AsOpTx>(host: &OpEvm<'_, X>) -> bool {
    host.config_spec_id().is_enabled_in(OpSpecId::REGOLITH)
}

#[cfg(test)]
mod tests {
    use crate::{DepositFailure, OpEvmTypes, OpSpecId, OpTx, OpTxResult, OpVersion};
    use alloy_consensus::transaction::Recovered;
    use alloy_primitives::{Address, Bytes, TxKind, U256, bytes};
    use evm2::{AccountInfo, bytecode::Bytecode, env::BlockEnv, evm::InMemoryDB};
    use op_alloy_consensus::TxDeposit;
    use rstest::rstest;

    const SENDER: Address = Address::repeat_byte(0x11);
    const TARGET: Address = Address::repeat_byte(0x22);

    /// Executes `tx` from [`SENDER`] on `spec`, with the sender at `sender_nonce`, or absent for
    /// `None`, and [`TARGET`] holding `target_code`.
    fn execute(
        spec: OpSpecId,
        sender_nonce: Option<u64>,
        target_code: Bytes,
        tx: TxDeposit,
    ) -> OpTxResult {
        let mut db = InMemoryDB::default();
        if let Some(nonce) = sender_nonce {
            db.insert_account_info(&SENDER, AccountInfo { nonce, ..Default::default() });
        }
        let code = Bytecode::new_raw(target_code);
        db.insert_account_info(
            &TARGET,
            AccountInfo { code_hash: code.hash_slow(), code: Some(code), ..Default::default() },
        );
        let block =
            BlockEnv::<OpEvmTypes> { gas_limit: U256::from(30_000_000), ..Default::default() };
        let mut evm =
            crate::op_evm(OpVersion::new(spec, 10), block, &mut db, crate::op_precompiles);
        let tx = TxDeposit { from: SENDER, ..tx };
        evm.transact(&Recovered::new_unchecked(OpTx::from(tx), SENDER)).unwrap().commit()
    }

    fn call(gas_limit: u64) -> TxDeposit {
        TxDeposit { to: TxKind::Call(TARGET), gas_limit, ..Default::default() }
    }

    /// Every deposit reports the sender's nonce before it, whether it executes, reverts or fails
    /// before or during execution, and whether the sender exists or not.
    #[rstest]
    #[case::success(OpSpecId::REGOLITH, Bytes::new(), call(100_000), true, None)]
    #[case::success_before_regolith(OpSpecId::BEDROCK, Bytes::new(), call(100_000), true, None)]
    #[case::creation(
        OpSpecId::REGOLITH,
        Bytes::new(),
        TxDeposit { to: TxKind::Create, gas_limit: 100_000, ..Default::default() },
        true,
        None
    )]
    #[case::revert(OpSpecId::REGOLITH, bytes!("60006000fd"), call(100_000), false, None)]
    #[case::system_tx_before_regolith(
        OpSpecId::BEDROCK,
        Bytes::new(),
        TxDeposit { is_system_transaction: true, ..call(100_000) },
        true,
        None
    )]
    #[case::system_tx_post_regolith(
        OpSpecId::REGOLITH,
        Bytes::new(),
        TxDeposit { is_system_transaction: true, ..call(100_000) },
        false,
        Some(DepositFailure::SystemTxPostRegolith)
    )]
    #[case::gas_limit_too_low(
        OpSpecId::REGOLITH,
        Bytes::new(),
        call(20_000),
        false,
        Some(DepositFailure::GasLimitTooLow)
    )]
    #[case::halted(
        OpSpecId::REGOLITH,
        bytes!("fe"),
        call(100_000),
        false,
        Some(DepositFailure::Halted)
    )]
    // The sender cannot fund the value, so the creation leaves the nonce as it is before it halts.
    #[case::unfunded_creation(
        OpSpecId::REGOLITH,
        Bytes::new(),
        TxDeposit {
            to: TxKind::Create,
            value: U256::from(1),
            gas_limit: 100_000,
            ..Default::default()
        },
        false,
        Some(DepositFailure::Halted)
    )]
    fn deposit_reports_the_nonce_before_it(
        #[case] spec: OpSpecId,
        #[case] target_code: Bytes,
        #[case] tx: TxDeposit,
        #[case] status: bool,
        #[case] failure: Option<DepositFailure>,
        #[values(None, Some(0), Some(5))] sender_nonce: Option<u64>,
    ) {
        let result = execute(spec, sender_nonce, target_code, tx);

        assert_eq!(result.status, status, "{result:?}");
        assert_eq!(result.ext.failed_deposit, failure);
        assert_eq!(result.ext.deposit_nonce, Some(sender_nonce.unwrap_or_default()));
    }
}
