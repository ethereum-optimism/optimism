use super::EngineClientError;
use alloy_consensus::{Header, Sealable, Sealed, TxReceipt};
use alloy_eips::{BlockId, BlockNumHash, BlockNumberOrTag};
use alloy_primitives::Log;
use alloy_provider::{Provider, RootProvider};
use kona_genesis::RollupConfig;
use kona_protocol::{L2BlockInfo, OutputRoot, Predeploys};
use op_alloy_network::Optimism;
use std::{cmp::Ordering, sync::Arc};
use tracing::{debug, trace, warn};

/// Read-only execution-layer handle that computes L2 outputs without Engine API mutations.
#[derive(Clone, Debug)]
pub struct EngineQueryClient {
    pub(super) cfg: Arc<RollupConfig>,
    pub(super) engine: RootProvider<Optimism>,
}

/// A block's header and the logs of its receipts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockLogs {
    /// The block's header, sealed with the block hash.
    pub header: Sealed<Header>,
    /// The logs of all the block's receipts, in block order.
    pub logs: Vec<Log>,
}

impl BlockLogs {
    /// The block's id.
    pub fn id(&self) -> BlockNumHash {
        BlockNumHash { number: self.header.number, hash: self.header.hash() }
    }
}

impl EngineQueryClient {
    /// Block `block` and the logs of its receipts, or `None` if the execution layer does not have
    /// it.
    ///
    /// The block's header must hash to the block hash, and the receipts are read by that hash:
    /// each must name the block and the block's transaction at its position. An execution layer
    /// that answers another block than the one asked for, a header that is not the block's, or
    /// receipts of another block, fails the read with [`EngineClientError::BlockMismatch`].
    pub async fn block_logs(&self, block: BlockId) -> Result<Option<BlockLogs>, EngineClientError> {
        let Some(read) = self.engine.get_block(block).await? else {
            return Ok(None);
        };
        let id = BlockNumHash { number: read.header.number, hash: read.header.hash };
        let mismatch = |reason: String| EngineClientError::BlockMismatch { block: id, reason };
        let header = read.header.inner.clone().seal_slow();
        if header.hash() != id.hash {
            return Err(mismatch(format!("its header hashes to {}", header.hash())));
        }
        let asked = match block {
            BlockId::Hash(hash) => hash.block_hash == id.hash,
            BlockId::Number(BlockNumberOrTag::Number(number)) => number == id.number,
            BlockId::Number(_) => true,
        };
        if !asked {
            return Err(mismatch(format!("asked for block {block}")));
        }
        let Some(receipts) = self.engine.get_block_receipts(BlockId::hash(id.hash)).await? else {
            return Ok(None);
        };
        let transactions = read.transactions.hashes();
        if receipts.len() != transactions.len() {
            return Err(mismatch(format!(
                "{} receipts for {} transactions",
                receipts.len(),
                transactions.len()
            )));
        }
        let mut logs = Vec::new();
        for (receipt, transaction) in receipts.into_iter().zip(transactions) {
            let receipt = receipt.inner;
            if receipt.block_hash != Some(id.hash) || receipt.transaction_hash != transaction {
                return Err(mismatch(format!(
                    "receipt of transaction {} in block {:?} where the block has transaction {transaction}",
                    receipt.transaction_hash, receipt.block_hash
                )));
            }
            logs.extend(receipt.inner.logs().iter().map(|log| log.inner.clone()));
        }
        Ok(Some(BlockLogs { header, logs }))
    }

    /// Reads the L2 block and computes its output using the active fork rules.
    pub async fn output_at_block(
        &self,
        block: BlockNumberOrTag,
    ) -> Result<(L2BlockInfo, OutputRoot), EngineClientError> {
        self.output_at_id(block.into()).await?.ok_or(EngineClientError::NoL2BlockFound(block))
    }

    /// Computes the output of block `block_number` on the canonical chain through `recorded_head`.
    ///
    /// Returns `None` when the EL cannot confirm that block right now, for example because
    /// `recorded_head` is not canonical or the chain was rewound during the query. A retry once
    /// the chain settles can succeed.
    pub async fn output_at_ancestor(
        &self,
        block_number: u64,
        recorded_head: BlockNumHash,
    ) -> Result<Option<(L2BlockInfo, OutputRoot)>, EngineClientError> {
        match block_number.cmp(&recorded_head.number) {
            Ordering::Equal => self.output_at_recorded_head(recorded_head).await,
            Ordering::Less => self.output_below_recorded_head(block_number, recorded_head).await,
            Ordering::Greater => {
                warn!(
                    block_number,
                    ?recorded_head,
                    "Recorded head is below the block it is recorded to have made safe"
                );
                Ok(None)
            }
        }
    }

    /// The recorded head is read by its hash, between two checks that it is canonical. The leading
    /// check keeps a record that was reorged out from reaching `eth_getProof`, which an EL can fail
    /// for a block off its canonical chain.
    async fn output_at_recorded_head(
        &self,
        recorded_head: BlockNumHash,
    ) -> Result<Option<(L2BlockInfo, OutputRoot)>, EngineClientError> {
        if !self.is_canonical(recorded_head).await? {
            return Ok(None);
        }
        trace!(?recorded_head, "Reading output of the recorded head");
        let Some(output) = self.output_at_id(BlockId::hash(recorded_head.hash)).await? else {
            warn!(?recorded_head, "EL does not have the recorded head");
            return Ok(None);
        };
        trace!(?recorded_head, "Read output of the recorded head");
        if output.0.block_info.id() != recorded_head {
            warn!(
                ?recorded_head,
                returned = ?output.0.block_info.id(),
                "EL returned a different block for the recorded head's hash"
            );
            return Ok(None);
        }
        Ok(self.is_canonical(recorded_head).await?.then_some(output))
    }

    /// A block below the recorded head is read by number, between two checks that the recorded
    /// head is canonical. Unlike a walk of parent hashes, those checks cannot tell a chain that
    /// switched away and back between them from one that never switched.
    async fn output_below_recorded_head(
        &self,
        block_number: u64,
        recorded_head: BlockNumHash,
    ) -> Result<Option<(L2BlockInfo, OutputRoot)>, EngineClientError> {
        if !self.is_canonical(recorded_head).await? {
            return Ok(None);
        }
        trace!(block_number, "Reading output of the canonical block at this height");
        let Some(output) = self.output_at_id(BlockId::number(block_number)).await? else {
            warn!(
                block_number,
                ?recorded_head,
                "EL has no block at this height below the canonical recorded head"
            );
            return Ok(None);
        };
        trace!(block = ?output.0.block_info.id(), "Read output of the canonical block");
        if output.0.block_info.number != block_number {
            warn!(
                block_number,
                returned = ?output.0.block_info.id(),
                "EL returned a block at a different height"
            );
            return Ok(None);
        }
        Ok(self.is_canonical(recorded_head).await?.then_some(output))
    }

    async fn is_canonical(&self, block: BlockNumHash) -> Result<bool, EngineClientError> {
        trace!(?block, "Checking block is canonical");
        let canonical = self.engine.get_block_by_number(block.number.into()).await?;
        let is_canonical = canonical.is_some_and(|canonical| canonical.header.hash == block.hash);
        if is_canonical {
            trace!(?block, "Block is canonical");
        } else {
            debug!(?block, "Block is not canonical");
        }
        Ok(is_canonical)
    }

    async fn output_at_id(
        &self,
        block: BlockId,
    ) -> Result<Option<(L2BlockInfo, OutputRoot)>, EngineClientError> {
        let Some(output_block) = self.engine.get_block(block).full().await? else {
            return Ok(None);
        };
        let consensus_block = output_block.clone().into_consensus();
        let block_info = L2BlockInfo::from_block_and_genesis::<op_alloy_consensus::OpTxEnvelope>(
            &consensus_block.map_transactions(|transaction| transaction.inner.inner.into_inner()),
            &self.cfg.genesis,
        )?;
        let message_passer_storage_root =
            if self.cfg.is_isthmus_active(output_block.header.timestamp) {
                output_block.header.withdrawals_root.ok_or(EngineClientError::NoWithdrawalsRoot)?
            } else {
                // The proof must describe the fetched block even if its height changes branches.
                self.engine
                    .get_proof(Predeploys::L2_TO_L1_MESSAGE_PASSER, Default::default())
                    .block_id(BlockId::hash(output_block.header.hash))
                    .await?
                    .storage_hash
            };
        let output = OutputRoot::from_parts(
            output_block.header.state_root,
            message_passer_storage_root,
            output_block.header.hash,
        );
        Ok(Some((block_info, output)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{RpcMock, rpc_block_with_hashes, rpc_receipt, test_engine_client};
    use alloy_consensus::Header;
    use alloy_primitives::{Address, B256, LogData};
    use op_alloy_rpc_types::OpTransactionReceipt;
    use serde_json::json;

    const TRANSACTIONS: [B256; 2] = [B256::repeat_byte(0xa1), B256::repeat_byte(0xa2)];

    fn header() -> Header {
        Header {
            number: 7,
            timestamp: 1014,
            parent_hash: B256::repeat_byte(6),
            ..Default::default()
        }
    }

    fn log(byte: u8) -> Log {
        Log {
            address: Address::repeat_byte(byte),
            data: LogData::new_unchecked(vec![B256::repeat_byte(byte)], Default::default()),
        }
    }

    /// The receipts of the two transactions of [`header`]'s block: two logs, then one.
    fn receipts(block_hash: B256) -> Vec<OpTransactionReceipt> {
        vec![
            rpc_receipt(block_hash, TRANSACTIONS[0], vec![log(1), log(2)]),
            rpc_receipt(block_hash, TRANSACTIONS[1], vec![log(3)]),
        ]
    }

    fn client() -> (EngineQueryClient, RpcMock) {
        let (engine, _, transport) = test_engine_client(Arc::new(RollupConfig::default()));
        (engine.query_client(), transport)
    }

    fn expect_block(transport: &RpcMock, block: Option<Header>) {
        transport.expect_params(
            "eth_getBlockByHash",
            json!([header().hash_slow(), false]),
            block.map(|header| rpc_block_with_hashes(header, TRANSACTIONS.to_vec())),
        );
    }

    fn expect_receipts(transport: &RpcMock, receipts: Vec<OpTransactionReceipt>) {
        transport.expect_params("eth_getBlockReceipts", json!([header().hash_slow()]), receipts);
    }

    /// The logs of a block are those of its receipts, in order, which are read by the hash of
    /// the block read.
    #[rstest::rstest]
    #[case::by_hash(BlockId::hash(header().hash_slow()), "eth_getBlockByHash", json!([header().hash_slow(), false]))]
    #[case::by_number(BlockId::number(7), "eth_getBlockByNumber", json!(["0x7", false]))]
    #[tokio::test]
    async fn the_logs_of_a_block_are_its_receipts_logs_in_order(
        #[case] id: BlockId,
        #[case] method: &'static str,
        #[case] params: serde_json::Value,
    ) {
        let (client, transport) = client();
        let hash = header().hash_slow();
        transport.expect_params(
            method,
            params,
            rpc_block_with_hashes(header(), TRANSACTIONS.to_vec()),
        );
        expect_receipts(&transport, receipts(hash));

        let read = client.block_logs(id).await.unwrap().unwrap();

        let header = header().seal_slow();
        assert_eq!(read, BlockLogs { header, logs: vec![log(1), log(2), log(3)] });
        assert_eq!(read.id(), BlockNumHash { number: 7, hash });
        transport.assert_finished();
    }

    /// A block whose header does not hash to the block hash the execution layer answered with it
    /// fails the read.
    #[tokio::test]
    async fn a_header_that_is_not_the_blocks_fails_the_read() {
        let (client, transport) = client();
        let mut block = rpc_block_with_hashes(header(), TRANSACTIONS.to_vec());
        block.header.hash = B256::repeat_byte(0xcc);
        transport.expect_params("eth_getBlockByNumber", json!(["0x7", false]), block);

        let err = client.block_logs(BlockId::number(7)).await.unwrap_err();

        assert!(matches!(err, EngineClientError::BlockMismatch { .. }), "{err:?}");
        transport.assert_finished();
    }

    #[tokio::test]
    async fn a_block_the_execution_layer_does_not_have_has_no_logs() {
        let (client, transport) = client();
        expect_block(&transport, None);

        assert_eq!(client.block_logs(BlockId::hash(header().hash_slow())).await.unwrap(), None);
        transport.assert_finished();
    }

    /// An execution layer that answers another block than the one asked for, or receipts that
    /// are not the block's, fails the read: no answer is built from a block and receipts that do
    /// not belong together.
    #[rstest::rstest]
    #[case::another_block(Header { number: 8, ..header() }, None)]
    #[case::receipts_of_another_block(header(), Some(receipts(B256::repeat_byte(0xbb))))]
    #[case::a_receipt_missing(header(), Some(receipts(header().hash_slow())[..1].to_vec()))]
    #[case::receipts_out_of_order(header(), Some(receipts(header().hash_slow()).into_iter().rev().collect()))]
    #[tokio::test]
    async fn data_not_of_the_block_fails_the_read(
        #[case] block: Header,
        #[case] receipts: Option<Vec<OpTransactionReceipt>>,
    ) {
        let (client, transport) = client();
        expect_block(&transport, Some(block));
        if let Some(receipts) = receipts {
            expect_receipts(&transport, receipts);
        }

        let err = client.block_logs(BlockId::hash(header().hash_slow())).await.unwrap_err();

        assert!(matches!(err, EngineClientError::BlockMismatch { .. }), "{err:?}");
        transport.assert_finished();
    }
}
