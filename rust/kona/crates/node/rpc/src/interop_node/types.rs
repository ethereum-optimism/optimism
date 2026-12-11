//! The wire types of the `interop` namespace a node serves a cross-chain verifier.

use alloy_consensus::Header;
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256};
use kona_interop::ExecutingMessage;
use kona_protocol::OutputRoot;
use serde::{Deserialize, Serialize};

/// The most log indexes one `interop_logsAt` request may name.
pub const MAX_LOG_INDEXES: usize = 1024;

/// The most executing messages one answer carries: `interop_blockAtTimestamp` carries a block's
/// first ones, and `interop_executingMessagesAt` serves the rest in pages of at most this many.
/// A full page stays well below the response size the node's RPC server sends.
pub const MAX_EXECUTING_MESSAGES: usize = 2048;

/// The answer to `interop_blockAtTimestamp`: the node's authority epoch, its derivation progress
/// and its local-safe block at the timestamp, all from one view of the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BlockAtTimestampResponse {
    /// The authority epoch the node derives under, as `interop_appliedEpoch` answers it.
    pub applied_epoch: Option<B256>,
    /// The L1 block derivation is at. Every L1 block strictly below it is fully processed.
    pub current_l1: BlockNumHash,
    /// The local-safe block at the timestamp. Absent while the node has not derived it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block: Option<LocalSafeBlock>,
}

/// A local-safe block with what a cross-chain verifier checks and records of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalSafeBlock {
    /// The block's header, which hashes to the block hash.
    pub header: Header,
    /// The storage root of the `L2ToL1MessagePasser` predeploy, part of the block's output root
    /// preimage with the header's state root and the block hash. From Isthmus on it is the
    /// header's withdrawals root.
    pub message_passer_storage_root: B256,
    /// The L1 block that first made the block safe.
    pub required_l1: BlockNumHash,
    /// The number of executing messages the block's logs declare.
    pub executing_message_count: u64,
    /// The block's first executing messages in log order, as many as there are up to
    /// [`MAX_EXECUTING_MESSAGES`].
    pub executing_messages: Vec<ExecutingMessageAt>,
}

impl LocalSafeBlock {
    /// The block's id, with the hash of its header.
    pub fn id(&self) -> BlockNumHash {
        BlockNumHash { number: self.header.number, hash: self.header.hash_slow() }
    }

    /// The block's output root preimage, with the hash of its header.
    pub fn output(&self) -> OutputRoot {
        OutputRoot::from_parts(
            self.header.state_root,
            self.message_passer_storage_root,
            self.header.hash_slow(),
        )
    }
}

/// An executing message, with the index of the log that declares it in its block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutingMessageAt {
    /// The index of the declaring log among all logs of the block.
    pub log_index: u32,
    /// The message.
    #[serde(flatten)]
    pub message: ExecutingMessage,
}

/// The answer to `interop_executingMessagesAt`: the block that was read, its executing-message
/// count, and a page of its executing messages.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecutingMessagesAtResponse {
    /// The block number.
    pub number: u64,
    /// The block hash.
    pub hash: B256,
    /// The number of executing messages the block's logs declare.
    pub executing_message_count: u64,
    /// The block's executing messages in log order, from the position asked for on, as many as
    /// asked for and there are.
    pub executing_messages: Vec<ExecutingMessageAt>,
}

/// A block named by its hash or by its number. By number, it is the execution layer's canonical
/// block at that height.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BlockRef {
    /// The block with this hash.
    Hash(B256),
    /// The canonical block at this height.
    Number(u64),
}

/// The answer to `interop_logsAt`: the header of the block that was read, its log count, and the
/// named logs it has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsAtResponse {
    /// The block's header, which hashes to the block hash.
    pub header: Header,
    /// The number of logs in the block, over all its receipts.
    pub log_count: u64,
    /// The named logs below `log_count`, by ascending index, each once.
    pub logs: Vec<InitiatingLog>,
}

/// What an executing message is checked against in the log it names: the log's emitter and the
/// hash of its payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitiatingLog {
    /// The index of the log among all logs of the block.
    pub log_index: u32,
    /// The address that emitted the log.
    pub origin: Address,
    /// The hash of the log's topics and data.
    pub payload_hash: B256,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::U256;
    use kona_interop::MessageIdentifier;
    use serde::de::DeserializeOwned;
    use serde_json::{Value, json};

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug>(
        value: &T,
        json: Value,
    ) {
        assert_eq!(serde_json::to_value(value).unwrap(), json);
        assert_eq!(&serde_json::from_value::<T>(json).unwrap(), value);
    }

    fn message_at() -> ExecutingMessageAt {
        ExecutingMessageAt {
            log_index: 3,
            message: ExecutingMessage {
                payloadHash: B256::repeat_byte(0x11),
                identifier: MessageIdentifier {
                    origin: Address::repeat_byte(0x22),
                    blockNumber: U256::from(7),
                    logIndex: U256::from(2),
                    timestamp: U256::from(1014),
                    chainId: U256::from(901),
                },
            },
        }
    }

    fn message_at_json() -> Value {
        json!({
            "logIndex": 3,
            "payloadHash": "0x1111111111111111111111111111111111111111111111111111111111111111",
            "identifier": {
                "origin": "0x2222222222222222222222222222222222222222",
                "blockNumber": "0x7",
                "logIndex": "0x2",
                "timestamp": "0x3f6",
                "chainID": "0x385",
            },
        })
    }

    #[test]
    fn an_executing_message_has_its_log_index_beside_the_interop_rpc_fields() {
        round_trip(&message_at(), message_at_json());
    }

    fn header() -> Header {
        Header {
            number: 7,
            parent_hash: B256::repeat_byte(0x06),
            state_root: B256::repeat_byte(0x47),
            timestamp: 1014,
            ..Default::default()
        }
    }

    /// A header has the wire form of a block header in the `eth` namespace, without the hash it
    /// hashes to.
    fn header_json() -> Value {
        let json = serde_json::to_value(header()).unwrap();
        assert_eq!(json["number"], "0x7");
        assert_eq!(json["parentHash"], json!(B256::repeat_byte(0x06)));
        assert!(json.get("hash").is_none());
        json
    }

    #[test]
    fn a_block_at_a_timestamp_has_the_camel_case_wire_form() {
        let response = BlockAtTimestampResponse {
            applied_epoch: Some(B256::repeat_byte(0xe1)),
            current_l1: BlockNumHash { number: 130, hash: B256::repeat_byte(0x82) },
            block: Some(LocalSafeBlock {
                header: header(),
                message_passer_storage_root: B256::repeat_byte(0x67),
                required_l1: BlockNumHash { number: 120, hash: B256::repeat_byte(0x78) },
                executing_message_count: 1,
                executing_messages: vec![message_at()],
            }),
        };

        round_trip(
            &response,
            json!({
                "appliedEpoch": "0xe1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1e1",
                "currentL1": {
                    "hash": "0x8282828282828282828282828282828282828282828282828282828282828282",
                    "number": 130,
                },
                "block": {
                    "header": header_json(),
                    "messagePasserStorageRoot": "0x6767676767676767676767676767676767676767676767676767676767676767",
                    "requiredL1": {
                        "hash": "0x7878787878787878787878787878787878787878787878787878787878787878",
                        "number": 120,
                    },
                    "executingMessageCount": 1,
                    "executingMessages": [message_at_json()],
                },
            }),
        );
    }

    /// Without a local-safe block at the timestamp, and without an epoch, only the progress is
    /// answered.
    #[test]
    fn a_timestamp_not_derived_yet_has_no_block() {
        let response = BlockAtTimestampResponse {
            applied_epoch: None,
            current_l1: BlockNumHash { number: 130, hash: B256::repeat_byte(0x82) },
            block: None,
        };

        round_trip(
            &response,
            json!({
                "appliedEpoch": null,
                "currentL1": {
                    "hash": "0x8282828282828282828282828282828282828282828282828282828282828282",
                    "number": 130,
                },
            }),
        );
    }

    #[test]
    fn a_page_of_executing_messages_has_the_camel_case_wire_form() {
        let response = ExecutingMessagesAtResponse {
            number: 7,
            hash: B256::repeat_byte(0x07),
            executing_message_count: 2049,
            executing_messages: vec![message_at()],
        };

        round_trip(
            &response,
            json!({
                "number": 7,
                "hash": "0x0707070707070707070707070707070707070707070707070707070707070707",
                "executingMessageCount": 2049,
                "executingMessages": [message_at_json()],
            }),
        );
    }

    /// A full page of the largest executing messages, in either answer that carries one, takes a
    /// small part of the response size a jsonrpsee server sends by default, which the node keeps.
    #[test]
    fn a_full_page_of_executing_messages_stays_well_below_the_response_limit() {
        let largest = ExecutingMessageAt {
            log_index: u32::MAX,
            message: ExecutingMessage {
                payloadHash: B256::repeat_byte(0xff),
                identifier: MessageIdentifier {
                    origin: Address::repeat_byte(0xff),
                    blockNumber: U256::from(u64::MAX),
                    logIndex: U256::from(u32::MAX),
                    timestamp: U256::from(u64::MAX),
                    chainId: U256::MAX,
                },
            },
        };
        let page = vec![largest; MAX_EXECUTING_MESSAGES];
        let id = BlockNumHash { number: u64::MAX, hash: B256::repeat_byte(0xff) };
        let step = BlockAtTimestampResponse {
            applied_epoch: Some(id.hash),
            current_l1: id,
            block: Some(LocalSafeBlock {
                header: Header {
                    number: u64::MAX,
                    timestamp: u64::MAX,
                    gas_limit: u64::MAX,
                    gas_used: u64::MAX,
                    base_fee_per_gas: Some(u64::MAX),
                    withdrawals_root: Some(id.hash),
                    blob_gas_used: Some(u64::MAX),
                    excess_blob_gas: Some(u64::MAX),
                    parent_beacon_block_root: Some(id.hash),
                    requests_hash: Some(id.hash),
                    extra_data: vec![0xff; 32].into(),
                    ..Default::default()
                },
                message_passer_storage_root: id.hash,
                required_l1: id,
                executing_message_count: u64::MAX,
                executing_messages: page.clone(),
            }),
        };
        let rest = ExecutingMessagesAtResponse {
            number: id.number,
            hash: id.hash,
            executing_message_count: u64::MAX,
            executing_messages: page,
        };

        let limit = jsonrpsee::core::TEN_MB_SIZE_BYTES as usize;
        let sizes =
            [serde_json::to_vec(&step).unwrap().len(), serde_json::to_vec(&rest).unwrap().len()];
        assert!(
            sizes.iter().all(|&size| size < limit / 8),
            "full pages take {sizes:?} bytes of {limit}"
        );
    }

    #[test]
    fn a_block_is_named_by_hash_or_by_number() {
        round_trip(
            &BlockRef::Hash(B256::repeat_byte(0x07)),
            json!({ "hash": "0x0707070707070707070707070707070707070707070707070707070707070707" }),
        );
        round_trip(&BlockRef::Number(7), json!({ "number": 7 }));
    }

    #[test]
    fn the_logs_of_a_block_have_the_camel_case_wire_form() {
        let response = LogsAtResponse {
            header: header(),
            log_count: 4,
            logs: vec![InitiatingLog {
                log_index: 2,
                origin: Address::repeat_byte(0x22),
                payload_hash: B256::repeat_byte(0x11),
            }],
        };

        round_trip(
            &response,
            json!({
                "header": header_json(),
                "logCount": 4,
                "logs": [{
                    "logIndex": 2,
                    "origin": "0x2222222222222222222222222222222222222222",
                    "payloadHash": "0x1111111111111111111111111111111111111111111111111111111111111111",
                }],
            }),
        );
    }
}
