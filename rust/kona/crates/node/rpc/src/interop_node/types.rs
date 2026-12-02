//! The wire types of the `interop` namespace a node serves a cross-chain verifier.

use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, B256};
use kona_interop::ExecutingMessage;
use kona_protocol::OutputRoot;
use serde::{Deserialize, Serialize};

/// The most log indexes one `interop_logsAt` request may name.
pub const MAX_LOG_INDEXES: usize = 1024;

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
    /// The block number.
    pub number: u64,
    /// The block hash.
    pub hash: B256,
    /// The hash of the block's parent.
    pub parent_hash: B256,
    /// The state root, part of the block's output root preimage.
    pub state_root: B256,
    /// The storage root of the `L2ToL1MessagePasser` predeploy, part of the block's output root
    /// preimage.
    pub message_passer_storage_root: B256,
    /// The L1 block that first made the block safe.
    pub required_l1: BlockNumHash,
    /// The executing messages the block's logs declare, in log order.
    pub executing_messages: Vec<ExecutingMessageAt>,
}

impl LocalSafeBlock {
    /// The block's id.
    pub const fn id(&self) -> BlockNumHash {
        BlockNumHash { number: self.number, hash: self.hash }
    }

    /// The block's output root preimage.
    pub const fn output(&self) -> OutputRoot {
        OutputRoot::from_parts(self.state_root, self.message_passer_storage_root, self.hash)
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

/// The answer to `interop_logsAt`: the block that was read, its log count, and the named logs it
/// has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogsAtResponse {
    /// The block number.
    pub number: u64,
    /// The block hash.
    pub hash: B256,
    /// The block timestamp.
    pub timestamp: u64,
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
    pub log_index: u64,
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

    #[test]
    fn a_block_at_a_timestamp_has_the_camel_case_wire_form() {
        let response = BlockAtTimestampResponse {
            applied_epoch: Some(B256::repeat_byte(0xe1)),
            current_l1: BlockNumHash { number: 130, hash: B256::repeat_byte(0x82) },
            block: Some(LocalSafeBlock {
                number: 7,
                hash: B256::repeat_byte(0x07),
                parent_hash: B256::repeat_byte(0x06),
                state_root: B256::repeat_byte(0x47),
                message_passer_storage_root: B256::repeat_byte(0x67),
                required_l1: BlockNumHash { number: 120, hash: B256::repeat_byte(0x78) },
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
                    "number": 7,
                    "hash": "0x0707070707070707070707070707070707070707070707070707070707070707",
                    "parentHash": "0x0606060606060606060606060606060606060606060606060606060606060606",
                    "stateRoot": "0x4747474747474747474747474747474747474747474747474747474747474747",
                    "messagePasserStorageRoot": "0x6767676767676767676767676767676767676767676767676767676767676767",
                    "requiredL1": {
                        "hash": "0x7878787878787878787878787878787878787878787878787878787878787878",
                        "number": 120,
                    },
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
            number: 7,
            hash: B256::repeat_byte(0x07),
            timestamp: 1014,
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
                "number": 7,
                "hash": "0x0707070707070707070707070707070707070707070707070707070707070707",
                "timestamp": 1014,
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
