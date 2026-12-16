//! RPC integration tests.

use alloy_consensus::{SignableTransaction, TxEip1559};
use alloy_genesis::Genesis;
use alloy_network::{TxSignerSync, eip2718::Encodable2718};
use alloy_primitives::{Address, B256, Bytes, TxKind};
use jsonrpsee::{
    RpcModule,
    core::client::{ClientT, Error as ClientError},
    rpc_params,
    server::ServerBuilder,
    types::error::METHOD_NOT_FOUND_CODE,
};
use reth_chainspec::{EthChainSpec, ForkCondition};
use reth_e2e_test_utils::wallet::Wallet;
use reth_network::types::NatResolver;
use reth_node_builder::{NodeBuilder, NodeHandle};
use reth_node_core::{
    args::{NetworkArgs, RpcServerArgs, RpcStateCacheArgs},
    node_config::NodeConfig,
};
use reth_optimism_chainspec::{OP_SEPOLIA, OpChainSpecBuilder, OpHardfork};
use reth_optimism_node::{OpNode, args::RollupArgs};
use reth_optimism_trie::{OpProofsStorage, db::MdbxProofsStorage};
use reth_rpc_api::{EthConfigApiClient, servers::AdminApiServer};
use reth_rpc_eth_api::helpers::EthTransactions;
use reth_rpc_server_types::{RethRpcModule, RpcModuleSelection};
use reth_tasks::Runtime;
use reth_transaction_pool::TransactionPool;
use std::sync::Arc;

// <https://github.com/paradigmxyz/reth/issues/19765>
#[tokio::test]
async fn test_admin_external_ip() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let exec = Runtime::test();

    let external_ip = "10.64.128.71".parse().unwrap();
    // Node setup
    let mut network_args = NetworkArgs::default()
        .with_unused_ports()
        .with_nat_resolver(NatResolver::ExternalIp(external_ip));
    network_args.discovery.discv5_port = Some(0);
    network_args.discovery.discv5_port_ipv6 = Some(0);
    let node_config = NodeConfig::test()
        .map_chain(OP_SEPOLIA.clone())
        .with_network(network_args)
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } =
        NodeBuilder::new(node_config).testing_node(exec).node(OpNode::default()).launch().await?;

    let api = node.add_ons_handle.admin_api();

    let info = api.node_info().await.unwrap();

    assert_eq!(info.ip, external_ip);

    Ok(())
}

#[tokio::test]
async fn test_retain_forwarded_txs() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let genesis: Genesis = serde_json::from_str(include_str!("../assets/genesis.json"))?;
    let chain_spec = Arc::new(
        OpChainSpecBuilder::optimism_sepolia().genesis(genesis).ecotone_activated().build(),
    );
    let chain_id = chain_spec.chain_id();
    let signer = Wallet::new(1).with_chain_id(chain_id).wallet_gen().remove(0);

    let mut tx = TxEip1559 {
        chain_id,
        gas_limit: 21_000,
        max_fee_per_gas: 20_000_000_000,
        max_priority_fee_per_gas: 1_000_000_000,
        to: TxKind::Call(Address::random()),
        ..Default::default()
    };
    let signature = signer.sign_transaction_sync(&mut tx)?;
    let signed = tx.into_signed(signature);
    let tx_hash = *signed.hash();
    let raw_tx: Bytes =
        op_alloy_consensus::OpPooledTransaction::Eip1559(signed).encoded_2718().into();

    let server = ServerBuilder::default().build("127.0.0.1:0").await?;
    let sequencer_url = format!("http://{}", server.local_addr()?);
    let mut module = RpcModule::new(());
    module.register_method("eth_sendRawTransaction", move |_params, _ctx, _ext| {
        Ok::<_, jsonrpsee::types::ErrorObjectOwned>(tx_hash)
    })?;
    let _server_handle = server.start(module);

    let exec = Runtime::test();
    for retain_forwarded_txs in [false, true] {
        let mut network_args = NetworkArgs::default().with_unused_ports();
        network_args.discovery.discv5_port = Some(0);
        network_args.discovery.discv5_port_ipv6 = Some(0);
        let node_config = NodeConfig::test()
            .map_chain(chain_spec.clone())
            .with_network(network_args)
            .with_rpc(RpcServerArgs::default().with_unused_ports());
        let op_node = OpNode::new(RollupArgs {
            sequencer: Some(sequencer_url.clone()),
            retain_forwarded_txs,
            ..Default::default()
        });

        let NodeHandle { node, node_exit_future: _ } =
            NodeBuilder::new(node_config).testing_node(exec.clone()).node(op_node).launch().await?;

        let forwarded_hash =
            EthTransactions::send_raw_transaction(node.add_ons_handle.eth_api(), raw_tx.clone())
                .await?;
        assert_eq!(forwarded_hash, tx_hash);
        assert_eq!(node.pool.len(), usize::from(retain_forwarded_txs));
        assert_eq!(node.pool.get(&tx_hash).is_some(), retain_forwarded_txs);
    }

    Ok(())
}

#[tokio::test]
async fn test_eth_config_endpoint_exists() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let exec = Runtime::test();

    // Node setup
    let network = OP_SEPOLIA.clone();
    let mut network_args = NetworkArgs::default().with_unused_ports();
    network_args.discovery.discv5_port = Some(0);
    network_args.discovery.discv5_port_ipv6 = Some(0);
    let node_config = NodeConfig::test()
        .map_chain(network.clone())
        .with_network(network_args)
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } =
        NodeBuilder::new(node_config).testing_node(exec).node(OpNode::default()).launch().await?;

    let client = node.add_ons_handle.rpc_server_handles().rpc.http_client().unwrap();
    let config = client.config().await?;
    assert_eq!(config.current.chain_id, network.clone().chain_id());

    Ok(())
}

/// Any non-zero Bedrock block; this is OP Mainnet's.
const BEDROCK_BLOCK: u64 = 105_235_063;

#[tokio::test]
async fn test_eth_capabilities_starts_at_bedrock() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let genesis: Genesis = serde_json::from_str(include_str!("../assets/genesis.json"))?;
    let chain_spec = Arc::new(
        OpChainSpecBuilder::optimism_sepolia()
            .genesis(genesis)
            .with_fork(OpHardfork::Bedrock, ForkCondition::Block(BEDROCK_BLOCK))
            .build(),
    );

    let exec = Runtime::test();
    let mut network_args = NetworkArgs::default().with_unused_ports();
    network_args.discovery.discv5_port = Some(0);
    network_args.discovery.discv5_port_ipv6 = Some(0);
    let node_config = NodeConfig::test()
        .map_chain(chain_spec)
        .with_network(network_args)
        .with_rpc(RpcServerArgs::default().with_unused_ports().with_http());

    let NodeHandle { node, node_exit_future: _ } =
        NodeBuilder::new(node_config).testing_node(exec).node(OpNode::default()).launch().await?;

    let client = node.add_ons_handle.rpc_server_handles().rpc.http_client().unwrap();
    let capabilities: serde_json::Value = client.request("eth_capabilities", rpc_params![]).await?;
    for resource in ["state", "tx", "logs", "receipts", "blocks", "stateproofs"] {
        assert_eq!(
            capabilities[resource]["oldestBlock"],
            format!("{BEDROCK_BLOCK:#x}"),
            "{resource}: {capabilities}"
        );
    }

    Ok(())
}

/// Methods that re-execute a block to compute its EIP-7928 block access list.
const BLOCK_ACCESS_LIST_METHODS: [&str; 5] = [
    "eth_getBlockAccessListByBlockHash",
    "eth_getBlockAccessListByBlockNumber",
    "eth_getBlockAccessList",
    "eth_getBlockAccessListRaw",
    "debug_getRawBlockAccessList",
];

async fn assert_block_access_list_methods_unserved(client: &impl ClientT, transport: &str) {
    for method in BLOCK_ACCESS_LIST_METHODS {
        let res = client.request::<serde_json::Value, _>(method, rpc_params![]).await;
        match res {
            Err(ClientError::Call(err)) if err.code() == METHOD_NOT_FOUND_CODE => {}
            other => panic!("{method} is served over {transport}: {other:?}"),
        }
    }
}

#[tokio::test]
async fn test_block_access_list_methods_unserved() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let exec = Runtime::test();
    let mut network_args = NetworkArgs::default().with_unused_ports();
    network_args.discovery.discv5_port = Some(0);
    network_args.discovery.discv5_port_ipv6 = Some(0);
    let node_config =
        NodeConfig::test().map_chain(OP_SEPOLIA.clone()).with_network(network_args).with_rpc(
            RpcServerArgs::default()
                .with_unused_ports()
                .with_http()
                .with_http_api(RpcModuleSelection::All),
        );

    let NodeHandle { node, node_exit_future: _ } =
        NodeBuilder::new(node_config).testing_node(exec).node(OpNode::default()).launch().await?;
    let handles = node.add_ons_handle.rpc_server_handles();

    assert_block_access_list_methods_unserved(&handles.rpc.http_client().unwrap(), "http").await;
    assert_block_access_list_methods_unserved(&handles.auth.http_client(), "auth").await;

    Ok(())
}

const PROOFS_HISTORY_METHODS: &[&str] =
    &["eth_getProof", "debug_executePayload", "debug_executionWitness", "debug_proofsSyncStatus"];

/// Returns whether `client` serves `eth_getProof` from the proofs store.
///
/// The test's proofs store is empty and rejects every block, so a proof of the latest block means
/// the request was answered from live state instead.
async fn serves_get_proof_from_proofs_store(client: &impl ClientT, transport: &str) -> bool {
    let res = client
        .request::<serde_json::Value, _>(
            "eth_getProof",
            rpc_params![Address::ZERO, Vec::<B256>::new(), "latest"],
        )
        .await;
    match res {
        Err(ClientError::Call(err)) => err.code() != METHOD_NOT_FOUND_CODE,
        Ok(_) => panic!("eth_getProof is answered from live state over {transport}"),
        Err(err) => panic!("eth_getProof request over {transport} failed: {err}"),
    }
}

/// Returns the [`PROOFS_HISTORY_METHODS`] that `client` serves.
async fn served_methods(client: &impl ClientT, transport: &str) -> Vec<&'static str> {
    let mut served = Vec::new();
    if serves_get_proof_from_proofs_store(client, transport).await {
        served.push("eth_getProof");
    }
    for &method in &PROOFS_HISTORY_METHODS[1..] {
        match client.request::<serde_json::Value, _>(method, rpc_params![]).await {
            Err(ClientError::Call(err)) if err.code() == METHOD_NOT_FOUND_CODE => {}
            Ok(_) | Err(ClientError::Call(_)) => served.push(method),
            Err(err) => panic!("{method} request over {transport} failed: {err}"),
        }
    }
    served
}

/// Launches a proofs-history node serving `api` over HTTP and WS and returns the
/// [`PROOFS_HISTORY_METHODS`] it serves there. Asserts that both transports serve the same
/// methods and that the auth port always serves `eth_getProof` from the proofs store.
async fn served_proofs_history_methods(api: RpcModuleSelection) -> eyre::Result<Vec<&'static str>> {
    let proofs_dir = tempfile::tempdir()?;
    let storage = MdbxProofsStorage::new(proofs_dir.path())
        .map_err(|e| eyre::eyre!("failed to create proofs storage: {e}"))?;
    let storage: OpProofsStorage<Arc<MdbxProofsStorage>> = Arc::new(storage).into();

    let exec = Runtime::test();
    let mut network_args = NetworkArgs::default().with_unused_ports();
    network_args.discovery.discv5_port = Some(0);
    network_args.discovery.discv5_port_ipv6 = Some(0);
    let node_config =
        NodeConfig::test().map_chain(OP_SEPOLIA.clone()).with_network(network_args).with_rpc(
            RpcServerArgs::default()
                .with_unused_ports()
                .with_http()
                .with_http_api(api.clone())
                .with_ws()
                .with_ws_api(api),
        );

    let op_node = OpNode::default();
    let NodeHandle { node, node_exit_future: _ } = NodeBuilder::new(node_config)
        .testing_node(exec)
        .with_types::<OpNode>()
        .with_components(op_node.components())
        .with_add_ons(op_node.add_ons_builder().with_proofs_history(storage).build())
        .launch()
        .await?;
    let handles = node.add_ons_handle.rpc_server_handles();
    assert!(serves_get_proof_from_proofs_store(&handles.auth.http_client(), "auth").await);

    let served = served_methods(&handles.rpc.http_client().unwrap(), "http").await;
    assert_eq!(served_methods(&handles.rpc.ws_client().await.unwrap(), "ws").await, served);
    Ok(served)
}

// <https://github.com/ethereum-optimism/optimism/issues/24623>
#[tokio::test]
async fn test_proofs_history_methods_follow_module_selection() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    assert_eq!(
        served_proofs_history_methods(RpcModuleSelection::All).await?,
        PROOFS_HISTORY_METHODS
    );
    assert_eq!(
        served_proofs_history_methods(
            [RethRpcModule::Eth, RethRpcModule::Net, RethRpcModule::Web3].into()
        )
        .await?,
        ["eth_getProof"]
    );
    assert!(
        served_proofs_history_methods([RethRpcModule::Net, RethRpcModule::Web3].into())
            .await?
            .is_empty()
    );

    Ok(())
}

#[tokio::test]
async fn test_computed_bal_cache_options_rejected() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let exec = Runtime::test();
    for (flag, cache) in [
        (
            "--rpc-cache.prewarm-bals",
            RpcStateCacheArgs { prewarm_bals: Some(0), ..Default::default() },
        ),
        (
            "--rpc-cache.cache-computed-bals",
            RpcStateCacheArgs { cache_computed_bals: true, ..Default::default() },
        ),
    ] {
        let mut network_args = NetworkArgs::default().with_unused_ports();
        network_args.discovery.discv5_port = Some(0);
        network_args.discovery.discv5_port_ipv6 = Some(0);
        let mut rpc = RpcServerArgs::default().with_unused_ports().with_http();
        rpc.rpc_state_cache = cache;
        let node_config = NodeConfig::test()
            .map_chain(OP_SEPOLIA.clone())
            .with_network(network_args)
            .with_rpc(rpc);

        let launched = NodeBuilder::new(node_config)
            .testing_node(exec.clone())
            .node(OpNode::default())
            .launch()
            .await;
        let err = launched.err().unwrap_or_else(|| panic!("node launched with {flag}"));
        assert!(err.to_string().contains(flag), "unexpected error for {flag}: {err:#}");
    }

    Ok(())
}
