//! Contains the transaction handlers of the OP EVM.
mod deposit;
mod fees;

pub use fees::{OpTxHandlerHooks, PaymentOverflow};

use crate::{AsOpTx, OpEvmTypes, OpSpecId, OpTxResult};
use alloy_eips::eip2718::{
    EIP1559_TX_TYPE_ID, EIP2930_TX_TYPE_ID, EIP7702_TX_TYPE_ID, LEGACY_TX_TYPE_ID,
};
use evm2::{
    ethereum::{eip1559, eip2930, eip7702, legacy},
    registry::{TxRegistry, TxRequest, handler},
};
use op_alloy_consensus::{DEPOSIT_TX_TYPE_ID, POST_EXEC_TX_TYPE_ID, TxPostExec};

/// Returns the transaction handlers of `spec`, by EIP-2718 transaction type.
///
/// The Ethereum transaction types run the Ethereum handlers with the OP fees of
/// [`OpTxHandlerHooks`]. EIP-7702 transactions are supported from Isthmus, and EIP-4844
/// transactions never. A post-exec transaction succeeds without executing anything, so that a
/// replay of the transactions of a block does not stop at it: the block that contains it defines
/// its effects.
pub fn op_tx_registry<X: AsOpTx>(spec: OpSpecId) -> TxRegistry<OpEvmTypes<X>, OpTxResult> {
    let mut registry = TxRegistry::new()
        .with_handler(
            LEGACY_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_legacy(),
            handler(
                legacy::prepare_with_hooks::<OpEvmTypes<X>, OpTxHandlerHooks>,
                legacy::execute_prepared::<OpEvmTypes<X>, OpTxHandlerHooks>,
            ),
        )
        .with_handler(
            EIP2930_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_eip2930(),
            handler(
                eip2930::prepare_with_hooks::<OpEvmTypes<X>, OpTxHandlerHooks>,
                eip2930::execute_prepared::<OpEvmTypes<X>, OpTxHandlerHooks>,
            ),
        )
        .with_handler(
            EIP1559_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_eip1559(),
            handler(
                eip1559::prepare_with_hooks::<OpEvmTypes<X>, OpTxHandlerHooks>,
                eip1559::execute_prepared::<OpEvmTypes<X>, OpTxHandlerHooks>,
            ),
        )
        .with_handler(
            DEPOSIT_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_deposit(),
            handler(deposit::prepare, deposit::execute),
        )
        .with_handler(
            POST_EXEC_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_post_exec(),
            handler(
                |_: &mut TxRequest<'_, '_, OpEvmTypes<X>, TxPostExec>| Ok(()),
                |_, ()| Ok(OpTxResult { status: true, ..Default::default() }),
            ),
        );
    if spec.is_enabled_in(OpSpecId::ISTHMUS) {
        registry.register(
            EIP7702_TX_TYPE_ID,
            |tx: &X| tx.op_tx().as_eip7702(),
            handler(
                eip7702::prepare_with_hooks::<OpEvmTypes<X>, OpTxHandlerHooks>,
                eip7702::execute_prepared::<OpEvmTypes<X>, OpTxHandlerHooks>,
            ),
        );
    }
    registry
}
