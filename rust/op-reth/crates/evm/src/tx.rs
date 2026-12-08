//! OP transaction environment types.

use alloy_consensus::Transaction;
use alloy_eips::{Typed2718, eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_primitives::{B256, Bytes, ChainId, TxKind, U256};
use op_evm2::{AsOpTx, OpTx};
use reth_evm::{FromRecoveredTx, FromTxWithEncoded, TransactionEnvMut};
use reth_optimism_primitives::OpTransactionSigned;
use reth_primitives_traits::{Recovered, WithEncoded};

/// The transaction that the OP EVM of op-reth executes: an [`OpTx`] that converts from op-reth's
/// signed transactions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpTxEnv(pub OpTx);

impl OpTxEnv {
    /// Returns the inner [`OpTx`].
    pub fn into_inner(self) -> OpTx {
        self.0
    }
}

impl From<OpTx> for OpTxEnv {
    fn from(tx: OpTx) -> Self {
        Self(tx)
    }
}

impl From<OpTransactionSigned> for OpTxEnv {
    fn from(tx: OpTransactionSigned) -> Self {
        Self(tx.into())
    }
}

impl AsOpTx for OpTxEnv {
    fn op_tx(&self) -> &OpTx {
        &self.0
    }
}

impl FromRecoveredTx<OpTransactionSigned> for OpTxEnv {
    fn from_recovered_tx(tx: Recovered<OpTransactionSigned>) -> Self {
        tx.into_inner().into()
    }
}

impl FromTxWithEncoded<OpTransactionSigned> for OpTxEnv {
    fn from_tx_with_encoded(tx: WithEncoded<Recovered<OpTransactionSigned>>) -> Self {
        let (encoded, tx) = tx.split();
        Self(OpTx::from_encoded(tx.into_inner(), encoded))
    }
}

impl TransactionEnvMut for OpTxEnv {
    fn set_gas_limit(&mut self, gas_limit: u64) {
        self.0.set_gas_limit(gas_limit);
    }

    fn set_access_list(&mut self, access_list: AccessList) {
        // reth's call env fills in the chain ID before `eth_createAccessList` gets here. A
        // transaction without one gets chain ID 0, as in reth's impl for `TxEnvelope`, which the
        // EVM's chain ID check rejects with an error.
        self.0.set_access_list(access_list, self.0.chain_id().unwrap_or_default());
    }
}

impl Typed2718 for OpTxEnv {
    fn ty(&self) -> u8 {
        self.0.ty()
    }
}

impl Transaction for OpTxEnv {
    fn chain_id(&self) -> Option<ChainId> {
        self.0.chain_id()
    }

    fn nonce(&self) -> u64 {
        self.0.nonce()
    }

    fn gas_limit(&self) -> u64 {
        self.0.gas_limit()
    }

    fn gas_price(&self) -> Option<u128> {
        self.0.gas_price()
    }

    fn max_fee_per_gas(&self) -> u128 {
        self.0.max_fee_per_gas()
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        self.0.max_priority_fee_per_gas()
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        self.0.max_fee_per_blob_gas()
    }

    fn priority_fee_or_price(&self) -> u128 {
        self.0.priority_fee_or_price()
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        self.0.effective_gas_price(base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        self.0.is_dynamic_fee()
    }

    fn kind(&self) -> TxKind {
        self.0.kind()
    }

    fn is_create(&self) -> bool {
        self.0.is_create()
    }

    fn value(&self) -> U256 {
        self.0.value()
    }

    fn input(&self) -> &Bytes {
        self.0.input()
    }

    fn access_list(&self) -> Option<&AccessList> {
        self.0.access_list()
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        self.0.blob_versioned_hashes()
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        self.0.authorization_list()
    }
}

/// Converter that builds an [`OpTxEnv`] from an
/// [`OpTransactionRequest`](op_alloy_rpc_types::OpTransactionRequest).
///
/// Implements `TxEnvConverter` for use in `RpcConverter`, bypassing the orphan rule
/// issue with `TryIntoTxEnv` (neither `OpTransactionRequest` nor the trait is local).
///
/// The transaction has an empty encoding, so it pays no L1 data fee and no operator fee.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpTxEnvConverter;

/// Error converting a call request into an [`OpTxEnv`].
#[derive(Debug, thiserror::Error)]
pub enum OpTxEnvError {
    /// The request is invalid for an Ethereum transaction.
    #[cfg(feature = "rpc")]
    #[error(transparent)]
    Eth(#[from] reth_rpc_eth_api::EthTxEnvError),
    /// The request is a blob transaction, which the OP Stack does not support.
    #[error("blob transactions are not supported")]
    BlobTransaction,
}

#[cfg(feature = "rpc")]
mod rpc_impl {
    use super::*;
    use evm2::ethereum::TxEnvelope;
    use op_alloy_rpc_types::OpTransactionRequest;
    use op_evm2::OpTypedTx;
    use reth_evm::ConfigureEvm;
    use reth_rpc_eth_api::{TryIntoTxEnv, transaction::TxEnvConverter};

    impl<Evm> TxEnvConverter<OpTransactionRequest, Evm> for OpTxEnvConverter
    where
        Evm: ConfigureEvm,
        reth_evm::TxEnvFor<Evm>: From<Recovered<OpTxEnv>>,
    {
        type Error = OpTxEnvError;

        fn convert_tx_env(
            &self,
            req: OpTransactionRequest,
            evm_env: &reth_evm::EvmEnvFor<Evm>,
        ) -> Result<reth_evm::TxEnvFor<Evm>, Self::Error> {
            let tx: Recovered<TxEnvelope> = req.as_ref().clone().try_into_tx_env(evm_env)?;
            let (tx, caller) = tx.into_parts();
            let tx = match tx {
                TxEnvelope::Legacy(tx) => OpTypedTx::Legacy(tx),
                TxEnvelope::Eip2930(tx) => OpTypedTx::Eip2930(tx),
                TxEnvelope::Eip1559(tx) => OpTypedTx::Eip1559(tx),
                TxEnvelope::Eip7702(tx) => OpTypedTx::Eip7702(tx),
                TxEnvelope::Eip4844(_) => return Err(OpTxEnvError::BlobTransaction),
            };
            Ok(Recovered::new_unchecked(OpTxEnv(OpTx::unencoded(tx)), caller).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::TxLegacy;
    use alloy_eips::eip2930::AccessListItem;
    use alloy_primitives::Address;
    use op_evm2::OpTypedTx;

    fn legacy(chain_id: Option<ChainId>) -> OpTxEnv {
        OpTxEnv(OpTx::unencoded(OpTypedTx::Legacy(TxLegacy { chain_id, ..Default::default() })))
    }

    fn access_list() -> AccessList {
        AccessList(vec![AccessListItem {
            address: Address::with_last_byte(1),
            storage_keys: vec![B256::with_last_byte(2)],
        }])
    }

    #[test]
    fn access_list_keeps_the_chain_id_of_a_legacy_transaction() {
        let mut tx = legacy(Some(10));
        tx.set_access_list(access_list());

        assert!(matches!(tx.0.tx, OpTypedTx::Eip2930(_)));
        assert_eq!(tx.chain_id(), Some(10));
        assert_eq!(tx.access_list(), Some(&access_list()));
    }

    #[test]
    fn access_list_gives_a_legacy_transaction_without_chain_id_chain_id_zero() {
        let mut tx = legacy(None);
        tx.set_access_list(access_list());

        assert!(matches!(tx.0.tx, OpTypedTx::Eip2930(_)));
        assert_eq!(tx.chain_id(), Some(0));
    }
}
