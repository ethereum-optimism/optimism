use std::time::SystemTime;

use alloy_consensus::{Block, EMPTY_OMMER_ROOT_HASH};
use alloy_eips::Encodable2718;
use alloy_primitives::Bytes;
use arbitrary::{Arbitrary, Unstructured};
use libp2p::bytes::BufMut;
use op_alloy_consensus::OpTxEnvelope;
use op_alloy_rpc_types_engine::OpExecutionPayloadEnvelope;

use crate::actors::generator::seed::SeedGenerator;

impl SeedGenerator {
    /// Generate a random V1 op execution payload.
    pub(crate) fn random_valid_payload(&mut self) -> anyhow::Result<OpExecutionPayloadEnvelope> {
        Ok(OpExecutionPayloadEnvelope::from_block_slow(&self.v1_valid_block())?)
    }

    fn valid_block(&mut self) -> Block<OpTxEnvelope> {
        // Simulate some random data
        let data = self.random_bytes(1024 * 1024);

        // Create unstructured data with the random bytes
        let u = Unstructured::new(&data);

        // Generate a random instance of MyStruct
        let mut block: Block<OpTxEnvelope> = Block::arbitrary_take_rest(u).unwrap();

        let transactions: Vec<Bytes> =
            block.body.transactions().map(|tx| tx.encoded_2718().into()).collect();

        let transactions_root =
            alloy_consensus::proofs::ordered_trie_root_with_encoder(&transactions, |item, buf| {
                buf.put_slice(item)
            });

        block.header.transactions_root = transactions_root;

        // We always need to set the base fee per gas to a positive value to ensure the block is
        // valid.
        block.header.base_fee_per_gas =
            Some(block.header.base_fee_per_gas.unwrap_or_default().saturating_add(1));

        let current_timestamp =
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs();
        block.header.timestamp = current_timestamp;

        block
    }

    /// Make the block v1 compatible
    fn v1_valid_block(&mut self) -> Block<OpTxEnvelope> {
        let mut block = self.valid_block();
        block.header.withdrawals_root = None;
        block.header.blob_gas_used = None;
        block.header.excess_blob_gas = None;
        block.header.parent_beacon_block_root = None;
        block.header.requests_hash = None;
        block.header.ommers_hash = EMPTY_OMMER_ROOT_HASH;
        block.header.difficulty = Default::default();
        block.header.nonce = Default::default();

        block
    }
}
