//! Tests for [`InteropNodeRpc`].

use super::*;
use crate::InteropNodeApiServer;
use alloy_primitives::B256;
use kona_engine::EngineState;
use tokio::sync::watch;

/// The epoch the engine published is the one served.
#[tokio::test]
async fn the_applied_epoch_is_the_engines() {
    let epoch = B256::repeat_byte(0xe1);
    let (state, receiver) =
        watch::channel(EngineState { applied_epoch: Some(epoch), ..Default::default() });
    let rpc = InteropNodeRpc::new(receiver);
    assert_eq!(rpc.applied_epoch().await.unwrap(), Some(epoch));

    state.send_modify(|state| state.applied_epoch = None);

    assert_eq!(rpc.applied_epoch().await.unwrap(), None);
}
