//! Contains the [`OpTx`] transaction type and the data availability size functions.
use crate::fast_lz::flz_compress_len;
use alloy_consensus::{Transaction, TxEip1559, TxEip2930, TxLegacy};
use alloy_eips::{Encodable2718, Typed2718, eip2930::AccessList, eip7702::SignedAuthorization};
use alloy_primitives::{B256, Bytes, ChainId, TxKind, U256};
use core::sync::atomic::{AtomicU32, Ordering};
use evm2::ethereum::LazyTxEip7702;
use op_alloy_consensus::{
    DEPOSIT_TX_TYPE_ID, OpTxEnvelope, POST_EXEC_TX_TYPE_ID, TxDeposit, TxPostExec,
};

/// <https://github.com/ethereum-optimism/op-geth/blob/647c346e2bef36219cc7b47d76b1cb87e7ca29e4/core/types/rollup_cost.go#L79>
const L1_COST_FASTLZ_COEF: u64 = 836_500;

/// <https://github.com/ethereum-optimism/op-geth/blob/647c346e2bef36219cc7b47d76b1cb87e7ca29e4/core/types/rollup_cost.go#L78>
/// Inverted to be used with `saturating_sub`.
const L1_COST_INTERCEPT: u64 = 42_585_600;

/// <https://github.com/ethereum-optimism/op-geth/blob/647c346e2bef36219cc7b47d76b1cb87e7ca29e4/core/types/rollup_cost.go#L82>
const MIN_TX_SIZE_SCALED: u64 = 100 * 1_000_000;

/// Estimates the compressed size of a transaction from its EIP-2718 encoding, scaled by 1e6.
pub fn estimate_tx_compressed_size(input: &[u8]) -> u64 {
    compressed_size_estimate(flz_compress_len(input))
}

/// Estimates the compressed size of a transaction from the `FastLZ` length of its encoding,
/// scaled by 1e6.
fn compressed_size_estimate(fastlz_size: u32) -> u64 {
    u64::from(fastlz_size)
        .saturating_mul(L1_COST_FASTLZ_COEF)
        .saturating_sub(L1_COST_INTERCEPT)
        .max(MIN_TX_SIZE_SCALED)
}

/// Computes a transaction's DA footprint from its EIP-2718 encoding, or zero for a deposit or
/// post-exec transaction.
///
/// <https://github.com/ethereum-optimism/specs/blob/main/specs/protocol/jovian/exec-engine.md#da-footprint-block-limit>
pub fn tx_da_footprint<T: Encodable2718>(tx: &T, da_footprint_gas_scalar: u64) -> u64 {
    encoded_tx_da_footprint(&tx.encoded_2718(), da_footprint_gas_scalar)
}

/// Computes a transaction's DA footprint from its complete EIP-2718 encoding, or zero for a
/// deposit or post-exec transaction.
///
/// `encoded_2718` must include the EIP-2718 transaction type byte, not only the inner transaction
/// payload.
///
/// <https://github.com/ethereum-optimism/specs/blob/main/specs/protocol/jovian/exec-engine.md#da-footprint-block-limit>
pub fn encoded_tx_da_footprint(encoded_2718: &[u8], da_footprint_gas_scalar: u64) -> u64 {
    da_footprint(
        encoded_2718,
        || estimate_tx_compressed_size(encoded_2718),
        da_footprint_gas_scalar,
    )
}

/// Returns the DA footprint of the transaction with the encoding `encoded_2718`, whose
/// [`estimate_tx_compressed_size`] is `compressed_size`.
fn da_footprint(
    encoded_2718: &[u8],
    compressed_size: impl FnOnce() -> u64,
    da_footprint_gas_scalar: u64,
) -> u64 {
    if matches!(encoded_2718.first(), Some(&(DEPOSIT_TX_TYPE_ID | POST_EXEC_TX_TYPE_ID))) {
        return 0;
    }

    compressed_size().saturating_div(1_000_000).saturating_mul(da_footprint_gas_scalar)
}

/// The `FastLZ` length of an encoding, once it is computed.
///
/// A length of `u32::MAX` is never stored and stands for one that is not computed yet. The
/// length is a function of the encoding, so concurrent first calls store the same value.
#[derive(Debug)]
struct FastLzLen(AtomicU32);

impl FastLzLen {
    const UNKNOWN: u32 = u32::MAX;

    const fn new() -> Self {
        Self(AtomicU32::new(Self::UNKNOWN))
    }

    /// Returns the `FastLZ` length of `encoded`, which must be the encoding that every earlier
    /// call passed.
    fn get_or_compute(&self, encoded: &[u8]) -> u32 {
        let stored = self.0.load(Ordering::Relaxed);
        if stored != Self::UNKNOWN {
            return stored;
        }
        let len = flz_compress_len(encoded);
        if len != Self::UNKNOWN {
            self.0.store(len, Ordering::Relaxed);
        }
        len
    }
}

impl Clone for FastLzLen {
    fn clone(&self) -> Self {
        Self(AtomicU32::new(self.0.load(Ordering::Relaxed)))
    }
}

/// Access to the [`OpTx`] inside the transaction type of an OP EVM: [`OpTx`] itself, or a type
/// that wraps one.
///
/// A crate that needs traits of another crate on the transaction type of its EVM wraps [`OpTx`]
/// in a type of its own and implements this trait for it.
///
/// The EVM picks the handler of a transaction by the [`Typed2718::ty`] of the wrapper and then
/// executes [`op_tx`](Self::op_tx), so the wrapper's type must be the type of the inner
/// transaction.
pub trait AsOpTx: Typed2718 + 'static {
    /// Returns the transaction that the EVM executes.
    fn op_tx(&self) -> &OpTx;
}

impl AsOpTx for OpTx {
    fn op_tx(&self) -> &OpTx {
        self
    }
}

/// A transaction as the OP EVM executes it: the typed transaction and its EIP-2718 encoding.
///
/// The L1 data fee and the operator fee are functions of the encoding. A transaction with an
/// empty encoding, such as a simulated call that was never signed, pays neither, but from Isthmus
/// it is still refunded the operator fee of its unused gas. The encoding is set when the
/// transaction is created and does not change.
#[derive(Clone, Debug)]
pub struct OpTx {
    /// The typed transaction.
    pub tx: OpTypedTx,
    encoded: Bytes,
    /// The `FastLZ` length of `encoded`, which the L1 data fee and the DA footprint both read.
    fastlz_len: FastLzLen,
}

impl PartialEq for OpTx {
    fn eq(&self, other: &Self) -> bool {
        self.tx == other.tx && self.encoded == other.encoded
    }
}

impl Eq for OpTx {}

impl OpTx {
    /// Creates a transaction from its typed form and the EIP-2718 encoding of the signed
    /// transaction.
    pub const fn new(tx: OpTypedTx, encoded: Bytes) -> Self {
        Self { tx, encoded, fastlz_len: FastLzLen::new() }
    }

    /// Returns the EIP-2718 encoding of the signed transaction. The EVM never reads it for a
    /// deposit or a post-exec transaction.
    pub const fn encoded(&self) -> &Bytes {
        &self.encoded
    }

    /// Returns [`estimate_tx_compressed_size`] of the encoding, computed on the first call.
    pub(crate) fn estimated_compressed_size(&self) -> u64 {
        compressed_size_estimate(self.fastlz_len.get_or_compute(&self.encoded))
    }

    /// Returns the DA footprint of the transaction, [`encoded_tx_da_footprint`] of its encoding.
    pub fn da_footprint(&self, da_footprint_gas_scalar: u64) -> u64 {
        da_footprint(&self.encoded, || self.estimated_compressed_size(), da_footprint_gas_scalar)
    }

    /// Creates a transaction with an empty encoding. See [`OpTx`] for the fees of one.
    pub const fn unencoded(tx: OpTypedTx) -> Self {
        Self::new(tx, Bytes::new())
    }

    /// Creates the transaction of `tx` with its encoding `encoded`, which must be the EIP-2718
    /// encoding of `tx`: the L1 data fee and the operator fee are computed from it.
    pub fn from_encoded(tx: OpTxEnvelope, encoded: Bytes) -> Self {
        let tx = match tx {
            OpTxEnvelope::Legacy(tx) => OpTypedTx::Legacy(tx.strip_signature()),
            OpTxEnvelope::Eip2930(tx) => OpTypedTx::Eip2930(tx.strip_signature()),
            OpTxEnvelope::Eip1559(tx) => OpTypedTx::Eip1559(tx.strip_signature()),
            OpTxEnvelope::Eip7702(tx) => {
                OpTypedTx::Eip7702(LazyTxEip7702::from_signed_authorizations(tx.strip_signature()))
            }
            OpTxEnvelope::Deposit(tx) => OpTypedTx::Deposit(tx.into_inner()),
            OpTxEnvelope::PostExec(tx) => OpTypedTx::PostExec(tx.into_inner()),
        };
        Self::new(tx, encoded)
    }

    /// Sets the gas limit. A post-exec transaction has none.
    ///
    /// The encoding stays as it is, and with it the L1 data fee, the operator fee and the DA
    /// footprint of the transaction.
    pub const fn set_gas_limit(&mut self, gas_limit: u64) {
        match &mut self.tx {
            OpTypedTx::Legacy(tx) => tx.gas_limit = gas_limit,
            OpTypedTx::Eip2930(tx) => tx.gas_limit = gas_limit,
            OpTypedTx::Eip1559(tx) => tx.gas_limit = gas_limit,
            OpTypedTx::Eip7702(tx) => tx.gas_limit = gas_limit,
            OpTypedTx::Deposit(tx) => tx.gas_limit = gas_limit,
            OpTypedTx::PostExec(_) => {}
        }
    }

    /// Sets the access list. A legacy transaction becomes an EIP-2930 one, as a call request
    /// with an access list would be, with `chain_id` if it has no chain ID of its own: an
    /// EIP-2930 transaction must name its chain. `chain_id` is the chain ID of the EVM that is
    /// to execute the transaction. A deposit and a post-exec transaction have no access list.
    ///
    /// The encoding stays as it is, and with it the L1 data fee, the operator fee and the DA
    /// footprint of the transaction.
    pub fn set_access_list(&mut self, access_list: AccessList, chain_id: ChainId) {
        match &mut self.tx {
            OpTypedTx::Legacy(tx) => {
                let TxLegacy {
                    chain_id: own_chain_id,
                    nonce,
                    gas_price,
                    gas_limit,
                    to,
                    value,
                    input,
                } = core::mem::take(tx);
                self.tx = OpTypedTx::Eip2930(TxEip2930 {
                    chain_id: own_chain_id.unwrap_or(chain_id),
                    nonce,
                    gas_price,
                    gas_limit,
                    to,
                    value,
                    access_list,
                    input,
                });
            }
            OpTypedTx::Eip2930(tx) => tx.access_list = access_list,
            OpTypedTx::Eip1559(tx) => tx.access_list = access_list,
            OpTypedTx::Eip7702(tx) => tx.access_list = access_list,
            OpTypedTx::Deposit(_) | OpTypedTx::PostExec(_) => {}
        }
    }
}

impl From<OpTxEnvelope> for OpTx {
    fn from(tx: OpTxEnvelope) -> Self {
        let encoded = tx.encoded_2718().into();
        Self::from_encoded(tx, encoded)
    }
}

impl From<TxDeposit> for OpTx {
    fn from(tx: TxDeposit) -> Self {
        Self::unencoded(OpTypedTx::Deposit(tx))
    }
}

impl From<TxPostExec> for OpTx {
    fn from(tx: TxPostExec) -> Self {
        Self::unencoded(OpTypedTx::PostExec(tx))
    }
}

/// The transaction types of the OP Stack, without signatures.
///
/// There is no EIP-4844 variant: the OP Stack does not support blob transactions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpTypedTx {
    /// Legacy transaction.
    Legacy(TxLegacy),
    /// EIP-2930 access-list transaction.
    Eip2930(TxEip2930),
    /// EIP-1559 dynamic-fee transaction.
    Eip1559(TxEip1559),
    /// EIP-7702 set-code transaction.
    Eip7702(LazyTxEip7702),
    /// Deposit transaction.
    Deposit(TxDeposit),
    /// Post-exec transaction. The EVM executes nothing for it.
    PostExec(TxPostExec),
}

macro_rules! as_variant {
    ($($(#[$doc:meta])* $name:ident: $variant:ident => $ty:ty,)*) => {
        impl OpTx {
            $(
                $(#[$doc])*
                pub const fn $name(&self) -> Option<&$ty> {
                    match &self.tx {
                        OpTypedTx::$variant(tx) => Some(tx),
                        _ => None,
                    }
                }
            )*
        }
    };
}

as_variant! {
    /// Returns the legacy transaction, if this is one.
    as_legacy: Legacy => TxLegacy,
    /// Returns the EIP-2930 transaction, if this is one.
    as_eip2930: Eip2930 => TxEip2930,
    /// Returns the EIP-1559 transaction, if this is one.
    as_eip1559: Eip1559 => TxEip1559,
    /// Returns the EIP-7702 transaction, if this is one.
    as_eip7702: Eip7702 => LazyTxEip7702,
    /// Returns the deposit transaction, if this is one.
    as_deposit: Deposit => TxDeposit,
    /// Returns the post-exec transaction, if this is one.
    as_post_exec: PostExec => TxPostExec,
}

macro_rules! delegate {
    ($self:expr, $method:ident $(, $arg:expr)*) => {
        match &$self.tx {
            OpTypedTx::Legacy(tx) => tx.$method($($arg),*),
            OpTypedTx::Eip2930(tx) => tx.$method($($arg),*),
            OpTypedTx::Eip1559(tx) => tx.$method($($arg),*),
            OpTypedTx::Eip7702(tx) => tx.$method($($arg),*),
            OpTypedTx::Deposit(tx) => tx.$method($($arg),*),
            OpTypedTx::PostExec(tx) => tx.$method($($arg),*),
        }
    };
}

impl Typed2718 for OpTx {
    fn ty(&self) -> u8 {
        delegate!(self, ty)
    }
}

impl Transaction for OpTx {
    fn chain_id(&self) -> Option<ChainId> {
        delegate!(self, chain_id)
    }

    fn nonce(&self) -> u64 {
        delegate!(self, nonce)
    }

    fn gas_limit(&self) -> u64 {
        delegate!(self, gas_limit)
    }

    fn gas_price(&self) -> Option<u128> {
        delegate!(self, gas_price)
    }

    fn max_fee_per_gas(&self) -> u128 {
        delegate!(self, max_fee_per_gas)
    }

    fn max_priority_fee_per_gas(&self) -> Option<u128> {
        delegate!(self, max_priority_fee_per_gas)
    }

    fn max_fee_per_blob_gas(&self) -> Option<u128> {
        delegate!(self, max_fee_per_blob_gas)
    }

    fn priority_fee_or_price(&self) -> u128 {
        delegate!(self, priority_fee_or_price)
    }

    fn effective_gas_price(&self, base_fee: Option<u64>) -> u128 {
        delegate!(self, effective_gas_price, base_fee)
    }

    fn is_dynamic_fee(&self) -> bool {
        delegate!(self, is_dynamic_fee)
    }

    fn kind(&self) -> TxKind {
        delegate!(self, kind)
    }

    fn is_create(&self) -> bool {
        delegate!(self, is_create)
    }

    fn value(&self) -> U256 {
        delegate!(self, value)
    }

    fn input(&self) -> &Bytes {
        delegate!(self, input)
    }

    fn access_list(&self) -> Option<&AccessList> {
        delegate!(self, access_list)
    }

    fn blob_versioned_hashes(&self) -> Option<&[B256]> {
        delegate!(self, blob_versioned_hashes)
    }

    fn authorization_list(&self) -> Option<&[SignedAuthorization]> {
        delegate!(self, authorization_list)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloy_consensus::{Sealable, Signed, TxEip7702};
    use alloy_eips::eip2930::AccessListItem;
    use alloy_primitives::{Address, Signature};
    use op_alloy_consensus::post_exec::{SDMGasEntry, build_post_exec_tx};

    fn signed<T>(tx: T) -> Signed<T> {
        Signed::new_unchecked(tx, Signature::test_signature(), B256::repeat_byte(0x55))
    }

    fn envelopes() -> [OpTxEnvelope; 6] {
        let to = TxKind::Call(Address::repeat_byte(0x22));
        [
            OpTxEnvelope::Legacy(signed(TxLegacy {
                nonce: 1,
                gas_limit: 21_000,
                to,
                ..Default::default()
            })),
            OpTxEnvelope::Eip2930(signed(TxEip2930 {
                nonce: 2,
                gas_limit: 22_000,
                to,
                ..Default::default()
            })),
            OpTxEnvelope::Eip1559(signed(TxEip1559 {
                nonce: 3,
                gas_limit: 23_000,
                to,
                ..Default::default()
            })),
            OpTxEnvelope::Eip7702(signed(TxEip7702 {
                nonce: 4,
                gas_limit: 24_000,
                ..Default::default()
            })),
            OpTxEnvelope::Deposit(
                TxDeposit { gas_limit: 25_000, to, mint: U256::from(7), ..Default::default() }
                    .seal_slow(),
            ),
            OpTxEnvelope::PostExec(
                build_post_exec_tx(42, vec![SDMGasEntry { index: 0, gas_refund: 7 }]).seal_slow(),
            ),
        ]
    }

    /// The conversion keeps the type, the fields and the encoding of every envelope variant.
    #[test]
    fn envelope_conversion_keeps_the_transaction() {
        for envelope in envelopes() {
            let tx = OpTx::from(envelope.clone());

            assert_eq!(tx.ty(), envelope.ty());
            assert_eq!(tx.nonce(), envelope.nonce());
            assert_eq!(tx.gas_limit(), envelope.gas_limit());
            assert_eq!(tx.kind(), envelope.kind());
            assert_eq!(tx.input(), envelope.input());
            assert_eq!(tx.encoded(), &Bytes::from(envelope.encoded_2718()));
        }
    }

    proptest::proptest! {
        /// The compressed size that a transaction keeps, and the L1 data fee and the DA footprint
        /// computed from it, are those of its encoding, on the first read, on later ones and on
        /// a clone, for random encodings and the encodings of each transaction type.
        #[test]
        fn kept_compressed_size_is_that_of_the_encoding(
            random in proptest::collection::vec(proptest::arbitrary::any::<u8>(), 0..600),
            scalar in proptest::arbitrary::any::<u16>(),
            l1_base_fee in 0u64..1_000_000_000_000,
        ) {
            use crate::{L1BlockInfo, OpSpecId};

            let info = L1BlockInfo {
                l1_base_fee: U256::from(l1_base_fee),
                l1_base_fee_scalar: U256::from(5_227),
                l1_blob_base_fee: Some(U256::from(1)),
                l1_blob_base_fee_scalar: Some(U256::from(1_014_213)),
                l1_fee_overhead: Some(U256::from(188)),
                ..Default::default()
            };
            let encodings = envelopes().map(|envelope| Bytes::from(envelope.encoded_2718()));
            for encoded in encodings.into_iter().chain([Bytes::from(random)]) {
                let tx = OpTx::new(OpTypedTx::Legacy(TxLegacy::default()), encoded.clone());
                let estimate = estimate_tx_compressed_size(&encoded);
                let footprint = encoded_tx_da_footprint(&encoded, scalar.into());
                for tx in [tx.clone(), tx] {
                    for _ in 0..2 {
                        proptest::prop_assert_eq!(tx.estimated_compressed_size(), estimate);
                        proptest::prop_assert_eq!(tx.da_footprint(scalar.into()), footprint);
                    }
                    for spec in [OpSpecId::ECOTONE, OpSpecId::FJORD, OpSpecId::JOVIAN] {
                        proptest::prop_assert_eq!(
                            info.tx_l1_cost(&tx, spec),
                            info.calculate_tx_l1_cost(&encoded, spec)
                        );
                    }
                }
            }
        }
    }

    /// A clone keeps a computed compressed size, and transactions compare by their typed form and
    /// encoding only.
    #[test]
    fn computed_compressed_size_is_cloned_and_ignored_by_equality() {
        let encoded = Bytes::from(envelopes()[2].encoded_2718());
        let computed = OpTx::new(OpTypedTx::Legacy(TxLegacy::default()), encoded.clone());
        let fresh = computed.clone();
        computed.estimated_compressed_size();

        let clone = computed.clone();
        assert_eq!(clone.fastlz_len.0.into_inner(), flz_compress_len(&encoded));
        assert_eq!(computed, fresh);
        assert_eq!(fresh.fastlz_len.0.into_inner(), FastLzLen::UNKNOWN);
    }

    #[test]
    fn deposit_conversion_keeps_the_deposit_fields() {
        let deposit = TxDeposit {
            source_hash: B256::repeat_byte(0x11),
            from: Address::repeat_byte(0x33),
            mint: U256::from(9),
            is_system_transaction: true,
            ..Default::default()
        };

        let tx = OpTx::from(OpTxEnvelope::Deposit(deposit.clone().seal_slow()));

        assert_eq!(tx.as_deposit(), Some(&deposit));
    }

    #[test]
    fn post_exec_conversion_keeps_the_payload() {
        let post_exec = build_post_exec_tx(7, vec![SDMGasEntry { index: 0, gas_refund: 42 }]);

        let tx = OpTx::from(OpTxEnvelope::PostExec(post_exec.clone().seal_slow()));

        assert_eq!(tx.tx, OpTypedTx::PostExec(post_exec.clone()));
        assert_eq!(tx.ty(), POST_EXEC_TX_TYPE_ID);
        assert_eq!(tx.chain_id(), None);
        assert_eq!(tx.gas_limit(), 0);
        assert_eq!(tx.input(), &post_exec.input);
        assert_eq!(tx.kind(), TxKind::Call(Address::ZERO));
        assert_eq!(tx.encoded(), &Bytes::from(post_exec.encoded_2718()));
    }

    #[test]
    fn set_gas_limit_changes_every_type_with_a_gas_limit() {
        for envelope in envelopes() {
            let mut tx = OpTx::from(envelope);

            tx.set_gas_limit(1_000_000);

            let expected = if tx.ty() == POST_EXEC_TX_TYPE_ID { 0 } else { 1_000_000 };
            assert_eq!(tx.gas_limit(), expected);
        }
    }

    #[test]
    fn set_access_list_upgrades_a_legacy_transaction() {
        let access_list = AccessList(vec![AccessListItem {
            address: Address::repeat_byte(0x11),
            storage_keys: vec![B256::ZERO],
        }]);

        for envelope in envelopes() {
            let mut tx = OpTx::from(envelope.clone());

            tx.set_access_list(access_list.clone(), 10);

            let has_access_list =
                !matches!(envelope, OpTxEnvelope::Deposit(_) | OpTxEnvelope::PostExec(_));
            assert_eq!(tx.access_list(), has_access_list.then_some(&access_list));
            let expected_type = if envelope.is_legacy() { 1 } else { envelope.ty() };
            assert_eq!(tx.ty(), expected_type);
            assert_eq!(tx.nonce(), envelope.nonce());
            assert_eq!(tx.gas_limit(), envelope.gas_limit());
            assert_eq!(
                tx.chain_id(),
                envelope.chain_id().or_else(|| has_access_list.then_some(10))
            );
        }
    }

    /// A legacy transaction without a chain ID that gets an access list executes on the chain
    /// of the EVM, and one with a chain ID keeps it.
    #[test]
    fn access_list_upgrade_takes_the_chain_id_of_the_evm() {
        use crate::{OpEvmTypes, OpSpecId, OpVersion, op_evm, op_precompiles};
        use alloy_consensus::transaction::Recovered;
        use evm2::{AccountInfo, env::BlockEnv, evm::InMemoryDB};

        let caller = Address::repeat_byte(0x11);
        let legacy = |chain_id| TxLegacy {
            chain_id,
            gas_limit: 30_000,
            to: TxKind::Call(Address::repeat_byte(0x22)),
            ..Default::default()
        };
        for (own_chain_id, executes) in [(None, true), (Some(10), true), (Some(1), false)] {
            let mut tx = OpTx::unencoded(OpTypedTx::Legacy(legacy(own_chain_id)));
            tx.set_access_list(AccessList::default(), 10);
            assert_eq!(tx.chain_id(), Some(own_chain_id.unwrap_or(10)));

            let mut db = InMemoryDB::default();
            db.insert_account_info(&caller, AccountInfo::default());
            let block =
                BlockEnv::<OpEvmTypes> { gas_limit: U256::from(30_000_000), ..Default::default() };
            let mut evm =
                op_evm(OpVersion::new(OpSpecId::ISTHMUS, 10), block, &mut db, op_precompiles);
            let result = evm.transact(&Recovered::new_unchecked(tx, caller));
            assert_eq!(result.is_ok(), executes, "{own_chain_id:?}: {result:?}");
        }
    }
}
