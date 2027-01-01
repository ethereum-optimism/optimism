#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/square.png",
    html_favicon_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/favicon.ico"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

mod graph;
pub use graph::{BlockWithReceipts, BlocksWithReceipts, MessageGraph};

mod rules;
pub use rules::MessageRules;

mod traits;
pub use traits::{InitiatingLogs, InteropProvider, LogCommitment};

mod safety;

mod errors;
pub use errors::{MessageGraphError, MessageGraphResult, SuperRootError, SuperRootResult};

mod root;
pub use root::{OutputRootWithChain, SuperRoot};

mod message;
pub use message::{
    EnrichedExecutingMessage, ExecutingDescriptor, ExecutingMessage, MessageIdentifier,
    RawMessagePayload, extract_executing_messages, parse_log_to_executing_message,
    parse_logs_to_executing_msgs,
};

pub use kona_genesis::{
    ChainDependency, DependencySet, MessageExpiryOverride, MessageExpiryOverrideTooLong,
};

pub use op_alloy_consensus::interop::SafetyLevel;

mod access_list;
pub use access_list::{
    MAX_ACCESSES_PER_TX, MAX_ENTRIES_PER_ACCESS, parse_access_list_item_to_inbox_entries,
    parse_access_list_items_to_inbox_entries,
};

mod constants;
pub use constants::{MESSAGE_EXPIRY_WINDOW, SUPER_ROOT_VERSION};

#[cfg(any(test, feature = "test-utils"))]
mod test_util;
#[cfg(any(test, feature = "test-utils"))]
pub use test_util::{
    ChainBuilder, ExecutingMessageBuilder, InteropProviderError, LeafList, MockInteropProvider,
    SuperchainBuilder,
};
