//! Blocks and their receipts, as the execution layer serves them to a block's logs read.

use super::TestRpcBlock;
use alloy_consensus::{Header, Receipt, ReceiptWithBloom};
use alloy_primitives::{Address, B256, Log};
use alloy_rpc_types_eth::{BlockTransactions, Header as RpcHeader};
use op_alloy_consensus::OpReceipt;
use op_alloy_rpc_types::OpTransactionReceipt;

/// The block `header` with its transactions named by hash, as `eth_getBlockByHash` and
/// `eth_getBlockByNumber` serve it without full transactions.
pub fn rpc_block_with_hashes(header: Header, transactions: Vec<B256>) -> TestRpcBlock {
    TestRpcBlock::new(RpcHeader::new(header), BlockTransactions::Hashes(transactions))
}

/// The receipt of `transaction` in the block with hash `block_hash`, with `logs`.
pub fn rpc_receipt(block_hash: B256, transaction: B256, logs: Vec<Log>) -> OpTransactionReceipt {
    let logs = logs
        .into_iter()
        .map(|inner| alloy_rpc_types_eth::Log {
            inner,
            block_hash: Some(block_hash),
            ..Default::default()
        })
        .collect();
    OpTransactionReceipt {
        inner: alloy_rpc_types_eth::TransactionReceipt {
            inner: ReceiptWithBloom {
                receipt: OpReceipt::Eip1559(Receipt {
                    status: true.into(),
                    cumulative_gas_used: 0,
                    logs,
                }),
                logs_bloom: Default::default(),
            },
            transaction_hash: transaction,
            transaction_index: None,
            block_hash: Some(block_hash),
            block_number: None,
            gas_used: 0,
            effective_gas_price: 0,
            blob_gas_used: None,
            blob_gas_price: None,
            from: Address::ZERO,
            to: None,
            contract_address: None,
        },
        l1_block_info: Default::default(),
        op_gas_refund: None,
    }
}
