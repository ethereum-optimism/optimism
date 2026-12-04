#![doc = include_str!("../README.md")]
#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/square.png",
    html_favicon_url = "https://raw.githubusercontent.com/ethereum-optimism/optimism/develop/rust/kona/assets/favicon.ico",
    issue_tracker_base_url = "https://github.com/ethereum-optimism/optimism/issues/"
)]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[macro_use]
extern crate tracing;

mod admin;
pub use admin::{
    AdminRpc, SequencerAdminAPIError, SequencerAdminCommand, SequencerAdminHandle, SequencerState,
};

mod config;
pub use config::RpcBuilder;

mod p2p;
pub use p2p::P2pRpc;

mod response;
pub use response::SafeHeadResponse;

mod output;
pub use output::OutputResponse;

mod jsonrpsee;
pub use jsonrpsee::{
    AdminApiServer, HealthzApiServer, InteropAuthorityApiServer, InteropNodeApiServer,
    MinerApiExtServer, OpAdminApiServer, OpP2PApiServer, OpStackApiServer, RollupNodeApiServer,
    SuperRootApiServer,
};

#[cfg(feature = "client")]
pub use jsonrpsee::{
    InteropAuthorityApiClient, InteropNodeApiClient, OpStackApiClient, RollupNodeApiClient,
    SuperRootApiClient,
};

mod opstack;
pub use opstack::{OpStackRpc, PayloadInfo, SignedExecutionPayloadEnvelope};

mod rollup;
pub use rollup::RollupRpc;

#[cfg(test)]
mod test_utils;

mod plain_error;

mod safe_db_error;

mod local_safe;

mod interop_node;
pub use interop_node::{
    BlockAtTimestampResponse, BlockRef, ExecutingMessageAt, ExecutingMessagesAtResponse,
    HISTORY_UNAVAILABLE_CODE, INCONSISTENT_EXECUTION_LAYER_CODE, InitiatingLog, InteropNodeRpc,
    LocalSafeBlock, LogsAtResponse, MAX_EXECUTING_MESSAGES, MAX_LOG_INDEXES,
    SAFE_DB_NOT_ENABLED_CODE,
};

mod superroot;
pub use superroot::{
    ChainIdAndOutput, DecimalChainId, OutputV0Response, OutputWithRequiredL1,
    SuperRootAtTimestampResponse, SuperRootResponseData, SuperRootRpc, SuperV1Response,
};

mod l1_watcher;
pub use l1_watcher::{L1State, L1WatcherQueries, L1WatcherQuerySender};

mod health;
pub use health::{HealthzResponse, HealthzRpc};
