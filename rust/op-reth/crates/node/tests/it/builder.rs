//! Node builder setup tests.

use alloy_primitives::{Bytes, address};
use evm2::{
    Precompiles,
    evm::precompile::PrecompileOutput,
    precompiles::{Precompile, PrecompileId},
};
use op_evm2::{OpSpecId, op_precompile_map};
use reth_db::test_utils::create_test_rw_db;
use reth_node_api::{FullNodeComponents, NodeTypesWithDBAdapter};
use reth_node_builder::{
    BuilderContext, FullNodeTypes, Node, NodeBuilder, NodeConfig, NodeTypes,
    components::ExecutorBuilder,
};
use reth_optimism_chainspec::{OP_MAINNET, OP_SEPOLIA, OpChainSpec};
use reth_optimism_evm::OpRethEvmTypes;
use reth_optimism_node::{OpEvmConfig, OpExecutorBuilder, OpNode, args::RollupArgs};
use reth_optimism_primitives::OpPrimitives;
use reth_provider::providers::BlockchainProvider;
use std::borrow::Cow;

#[test]
fn test_basic_setup() {
    // parse CLI -> config
    let config = NodeConfig::new(OP_MAINNET.clone());
    let db = create_test_rw_db();
    let args = RollupArgs::default();
    let op_node = OpNode::new(args);
    let _builder = NodeBuilder::new(config)
        .with_database(db)
        .with_types_and_provider::<OpNode, BlockchainProvider<NodeTypesWithDBAdapter<OpNode, _>>>()
        .with_components(op_node.components())
        .with_add_ons(op_node.add_ons())
        .on_component_initialized(move |ctx| {
            let _provider = ctx.provider();
            Ok(())
        })
        .on_node_started(|_full_node| Ok(()))
        .on_rpc_started(|_ctx, handles| {
            let _client = handles.rpc.http_client();
            Ok(())
        })
        .extend_rpc_modules(|ctx| {
            let _ = ctx.config();
            let _ = ctx.node().provider();

            Ok(())
        })
        .check_launch();
}

#[test]
fn test_setup_custom_precompiles() {
    /// Returns the OP precompiles of `spec` and a Unichain custom precompile.
    fn uni_precompiles(spec: OpSpecId) -> Precompiles<OpRethEvmTypes> {
        let mut precompiles = Precompiles::new(Cow::Owned(op_precompile_map(spec)));
        precompiles.as_map_mut().insert(Precompile::new(
            address!("0x0000000000000000000000000000000000756e69"),
            PrecompileId::custom("custom"),
            |_, _, _| Ok(PrecompileOutput::new(Bytes::new())),
        ));
        precompiles
    }

    /// Unichain executor builder.
    ///
    /// This is a type-level/builder-plumbing test for downstream OP Stack chains that need to
    /// customize the EVM executor, for example to add chain-specific precompiles. `check_launch`
    /// does not execute a block or call the custom precompile; it verifies that a custom executor
    /// builder with custom precompiles and OP node components compose into a launchable node
    /// config.
    struct UniExecutorBuilder;

    impl<Node> ExecutorBuilder<Node> for UniExecutorBuilder
    where
        Node: FullNodeTypes<Types: NodeTypes<ChainSpec = OpChainSpec, Primitives = OpPrimitives>>,
    {
        type EVM = OpEvmConfig;

        async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
            let evm_config = OpExecutorBuilder::default().build_evm(ctx).await?;
            Ok(evm_config.with_precompiles(uni_precompiles))
        }
    }

    NodeBuilder::new(NodeConfig::new(OP_SEPOLIA.clone()))
        .with_database(create_test_rw_db())
        .with_types::<OpNode>()
        .with_components(
            OpNode::default()
                .components()
                // Custom EVM configuration
                .executor(UniExecutorBuilder),
        )
        .check_launch();
}
