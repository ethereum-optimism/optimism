//! In-memory preimage oracle and fixture helpers for the tests of this crate.

use crate::{BootInfo, PreState};
use alloc::{boxed::Box, collections::BTreeMap, format, sync::Arc, vec::Vec};
use alloy_consensus::{Header, Sealed};
use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{B256, Sealable, keccak256};
use alloy_rlp::BufMut;
use async_trait::async_trait;
use kona_genesis::RollupConfig;
use kona_interop::{DependencySet, SuperRoot};
use kona_preimage::{
    HintWriterClient, PreimageKey, PreimageKeyType, PreimageOracleClient,
    errors::PreimageOracleResult,
};
use kona_registry::HashMap;
use op_alloy_consensus::OpReceiptEnvelope;

/// In-memory preimage oracle for testing.
#[derive(Debug, Clone, Default)]
pub(crate) struct MockCommsClient {
    pub(crate) preimages: BTreeMap<[u8; 32], Vec<u8>>,
    pub(crate) reads: Arc<spin::Mutex<Vec<PreimageKey>>>,
}

#[async_trait]
impl PreimageOracleClient for MockCommsClient {
    async fn get(&self, key: PreimageKey) -> PreimageOracleResult<Vec<u8>> {
        self.reads.lock().push(key);
        let raw_key: [u8; 32] = key.into();
        self.preimages.get(&raw_key).cloned().ok_or_else(|| {
            kona_preimage::errors::PreimageOracleError::Other(format!(
                "preimage not found: 0x{}",
                alloy_primitives::hex::encode(raw_key)
            ))
        })
    }

    async fn get_exact(&self, key: PreimageKey, buf: &mut [u8]) -> PreimageOracleResult<()> {
        let data = self.get(key).await?;
        if data.len() != buf.len() {
            return Err(kona_preimage::errors::PreimageOracleError::Other(
                "length mismatch".into(),
            ));
        }
        buf.copy_from_slice(&data);
        Ok(())
    }
}

#[async_trait]
impl HintWriterClient for MockCommsClient {
    async fn write(&self, _hint: &str) -> PreimageOracleResult<()> {
        Ok(())
    }
}

pub(crate) fn boot_info(rollup_configs: HashMap<u64, RollupConfig>) -> BootInfo {
    BootInfo {
        l1_head: B256::ZERO,
        agreed_pre_state_commitment: B256::ZERO,
        agreed_pre_state: PreState::SuperRoot(SuperRoot::new(0, Vec::new())),
        claimed_post_state: B256::ZERO,
        claimed_l2_timestamp: 0,
        rollup_configs,
        dependency_set: DependencySet {
            dependencies: Default::default(),
            override_message_expiry_window: None,
        },
        l1_config: Default::default(),
    }
}

pub(crate) fn insert_test_header(client: &mut MockCommsClient, header: Header) -> Sealed<Header> {
    let header = header.seal_slow();
    let key = PreimageKey::new(*header.hash(), PreimageKeyType::Keccak256);
    client.preimages.insert(key.into(), alloy_rlp::encode(header.inner()));
    header
}

pub(crate) fn insert_test_receipts(
    client: &mut MockCommsClient,
    receipts: &[OpReceiptEnvelope],
) -> B256 {
    insert_ordered_trie(client, receipts, |receipt, out| receipt.encode_2718(out))
}

pub(crate) fn insert_ordered_trie<T>(
    client: &mut MockCommsClient,
    items: &[T],
    encode: impl FnMut(&T, &mut dyn BufMut),
) -> B256 {
    let mut trie = kona_mpt::ordered_trie_with_encoder(items, encode);
    let root = trie.root();
    for node in trie.take_proof_nodes().into_inner().into_values() {
        let key = PreimageKey::new(*keccak256(&node), PreimageKeyType::Keccak256);
        client.preimages.insert(key.into(), node.to_vec());
    }
    root
}
