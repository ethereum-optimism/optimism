//! A custom node launcher for [`OpNode`].

use crate::{OpAddOns, OpNode, OpNodeComponentBuilder};
use alloy_consensus::BlockHeader;
use alloy_rpc_types_engine::JwtSecret;
use futures::{FutureExt, StreamExt, stream::FusedStream, stream_select};
use reth_chainspec::{EthChainSpec, EthereumHardforks};
use reth_db::DatabaseEnv;
use reth_engine_tree::{
    chain::{ChainEvent, ChainOrchestrator, FromOrchestrator},
    download::BasicBlockDownloader,
    engine::{
        EngineApiKind, EngineApiRequest, EngineApiRequestHandler, EngineHandler,
        EngineRequestHandler,
    },
    persistence::PersistenceHandle,
    tree::EngineApiTreeHandler,
};
use reth_engine_util::EngineMessageStreamExt;
use reth_exex::ExExManagerHandle;
use reth_network::{
    BlockDownloaderProvider, NetworkSyncUpdater, SyncState, types::BlockRangeUpdate,
};
use reth_node_builder::{
    AddOns, AddOnsContext, BuiltPayload, ConsensusEngineHandle, FullNode, LaunchContext,
    LaunchNode, Node, NodeAdapter, NodeAddOns, NodeBuilderWithComponents, NodeComponents,
    NodeComponentsBuilder, NodeHandle, NodeTypesAdapter, NodeTypesWithDBAdapter, RethFullAdapter,
    TreeConfig,
    common::{Attached, LaunchContextWith, WithConfigs},
    hooks::NodeHooks,
    rpc::{EngineShutdown, EngineValidatorAddOn, EngineValidatorBuilder, RpcHandle},
    setup::build_networked_pipeline,
    sync::{BackfillClientFor, BackfillContext, BackfillSyncBuilder, PipelineBackfill},
};
use reth_node_core::{args::PruneConfigKind, exit::NodeExitFuture, primitives::Head};
use reth_node_events::node;
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_evm::OpEvmConfig;
use reth_optimism_primitives::OpPrimitives;
use reth_provider::{
    BlockNumReader, ProviderFactory, StorageSettingsCache, providers::BlockchainProvider,
};
use reth_storage_overlay::OverlayManager;
use reth_tokio_util::EventSender;
use reth_tracing::tracing::{debug, error, info};
use std::{future::Future, pin::Pin, sync::Arc};
use tokio::sync::{mpsc::unbounded_channel, oneshot};
use tokio_stream::wrappers::UnboundedReceiverStream;

/// Node types plus database and provider: what `builder.node(OpNode)` sets in `launch_node`.
type OpFullTypes = RethFullAdapter<DatabaseEnv, OpNode>;

/// Builds the pool, EVM config, network, payload builder and consensus of an [`OpNode`].
type OpComponentsBuilder = OpNodeComponentBuilder<OpFullTypes>;

/// The components that [`OpComponentsBuilder`] builds.
type OpComponents = <OpComponentsBuilder as NodeComponentsBuilder<OpFullTypes>>::Components;

/// Node types plus their built components.
type OpNodeAdapter = NodeAdapter<OpFullTypes, OpComponents>;

/// The RPC and engine API add-ons of an [`OpNode`].
type OpNodeAddOns = OpAddOns<OpNodeAdapter>;

type OpNodeHandle = NodeHandle<OpNodeAdapter, OpNodeAddOns>;

type OpTarget = NodeBuilderWithComponents<OpFullTypes, OpComponentsBuilder, OpNodeAddOns>;

/// A custom launcher for [`OpNode`].
#[derive(Debug)]
pub struct AwesomeLauncher {
    ctx: LaunchContext,
    engine_tree_config: TreeConfig,
}

impl AwesomeLauncher {
    /// Creates a new launcher.
    pub const fn new(ctx: LaunchContext, engine_tree_config: TreeConfig) -> Self {
        Self { ctx, engine_tree_config }
    }
}

impl AwesomeLauncher {
    async fn launch_node(self, target: OpTarget) -> eyre::Result<OpNodeHandle> {
        let Self { ctx, engine_tree_config } = self;
        let NodeBuilderWithComponents {
            adapter: NodeTypesAdapter { database },
            rocksdb_provider,
            components_builder,
            add_ons: AddOns { hooks, exexs: installed_exex, add_ons },
            config,
        } = target;
        let NodeHooks { on_component_initialized, on_node_started, .. } = hooks;

        let disabled_stages = <OpNode as Node<OpFullTypes>>::disabled_stages();

        // Create the overlay manager that will be shared across the provider and engine.
        let overlay_manager =
            OverlayManager::<OpPrimitives>::new(ctx.task_executor.state_trie_overlay_worker_pool());

        let mut backfill = PipelineBackfill;

        // setup the launch context
        let ctx = ctx
        .with_configured_globals(engine_tree_config.reserved_cpu_cores())
        // load the toml config
        .with_loaded_toml_config(config)?
        // add resolved peers
        .with_resolved_peers()?
        // attach the database
        .attach(database.clone())
        // ensure certain settings take effect
        .with_adjusted_configs()
        // Create the provider factory with the shared overlay manager, letting the backfill
        // finish writes an earlier run left half-committed before the consistency check
        .with_provider_factory_and_recovery::<_, OpEvmConfig>(
            overlay_manager.clone(),
            rocksdb_provider,
            disabled_stages,
            |factory| {
                <PipelineBackfill as BackfillSyncBuilder<
                    NodeTypesWithDBAdapter<OpNode, DatabaseEnv>,
                    BackfillClientFor<OpFullTypes, OpComponents>,
                >>::recover(&mut backfill, factory)
            },
        )
        .await?
        .inspect(|_| {
            info!(target: "reth::cli", "Database opened");
        })
        .with_prometheus_server().await?
        .inspect(|this| {
            debug!(target: "reth::cli", chain=%this.chain_id(), genesis=?this.genesis_hash(), "Initializing genesis");
        })
        .with_genesis()?
        .inspect(|this: &LaunchContextWith<Attached<WithConfigs<OpChainSpec>, ProviderFactory<NodeTypesWithDBAdapter<OpNode, DatabaseEnv>>>>| {
            info!(target: "reth::cli", "\n{}", this.chain_spec().display_hardforks());
            let settings = this.provider_factory().cached_storage_settings();
            let pruning_mode =
                PruneConfigKind::from_config(&this.prune_config(), this.chain_spec().as_ref()).as_str();
            info!(target: "reth::cli", ?settings, ?pruning_mode, "Loaded storage settings");
        })
        .with_metrics_task()
        // passing FullNodeTypes as type parameter here so that we can build
        // later the components.
        .with_blockchain_db::<OpFullTypes, _>(move |provider_factory| {
            Ok(BlockchainProvider::new(provider_factory)?)
        })?
        .with_components(components_builder, on_component_initialized).await?;

        // spawn exexs if any
        let maybe_exex_manager_handle = ctx.launch_exex(installed_exex).await?;

        // create pipeline
        let network_handle = ctx.components().network().clone();
        let network_client = network_handle.fetch_client().await?;
        let (consensus_engine_tx, consensus_engine_rx) = unbounded_channel();

        let node_config = ctx.node_config();

        // We always assume that node is syncing after a restart
        network_handle.update_sync_state(SyncState::Syncing);

        let max_block = ctx.max_block(network_client.clone()).await?;

        let static_file_producer = ctx.static_file_producer();
        let static_file_producer_events = static_file_producer.lock().events();
        info!(target: "reth::cli", "StaticFileProducer initialized");

        let consensus = Arc::new(ctx.components().consensus().clone());

        let pipeline = build_networked_pipeline(
            &ctx.toml_config().stages,
            network_client.clone(),
            consensus.clone(),
            ctx.provider_factory().clone(),
            ctx.task_executor(),
            ctx.sync_metrics_tx(),
            ctx.prune_config(),
            max_block,
            static_file_producer,
            ctx.components().evm_config().clone(),
            maybe_exex_manager_handle.clone().unwrap_or_else(ExExManagerHandle::empty),
            ctx.era_import_source(),
            disabled_stages,
        )?;

        // The new engine writes directly to static files. This ensures that they're up to the tip.
        pipeline.move_to_static_files()?;

        let pipeline_events = pipeline.events();

        let mut pruner_builder = ctx.pruner_builder();
        if let Some(exex_manager_handle) = &maybe_exex_manager_handle {
            pruner_builder =
                pruner_builder.finished_exex_height(exex_manager_handle.finished_height());
        }
        let pruner = pruner_builder.build_with_provider_factory(ctx.provider_factory().clone());
        let pruner_events = pruner.events();
        info!(target: "reth::cli", prune_config=?ctx.prune_config(), "Pruner initialized");

        let event_sender = EventSender::default();

        let beacon_engine_handle = ConsensusEngineHandle::new(consensus_engine_tx.clone());

        // The JWT secret is only used by the auth server, so don't read or create it when the auth
        // server is disabled.
        let jwt_secret = if ctx.node_config().rpc.disable_auth_server {
            JwtSecret::random()
        } else {
            ctx.auth_jwt_secret()?
        };

        let add_ons_ctx = AddOnsContext {
            node: ctx.node_adapter().clone(),
            config: ctx.node_config(),
            beacon_engine_handle: beacon_engine_handle.clone(),
            jwt_secret,
            engine_events: event_sender.clone(),
            sender_recovery_cache: ctx.sender_recovery_cache().cloned(),
        };
        let validator_builder = add_ons.engine_validator_builder();

        // Build the engine validator with all required components
        let engine_validator = validator_builder
            .clone()
            .build_tree_validator(&add_ons_ctx, engine_tree_config.clone(), overlay_manager.clone())
            .await?;

        // Create the consensus engine stream with optional reorg
        let reorg_overlay_manager = overlay_manager.clone();
        let consensus_engine_stream = UnboundedReceiverStream::from(consensus_engine_rx)
            .maybe_skip_fcu(node_config.debug.skip_fcu)
            .maybe_skip_new_payload(node_config.debug.skip_new_payload)
            .maybe_reorg(
                ctx.blockchain_db().clone(),
                ctx.components().evm_config().clone(),
                || async {
                    validator_builder
                        .build_tree_validator(
                            &add_ons_ctx,
                            engine_tree_config.clone(),
                            reorg_overlay_manager.clone(),
                        )
                        .await
                },
                node_config.debug.reorg_frequency,
                node_config.debug.reorg_depth,
            )
            .await?
            // Store messages _after_ skipping so that `replay-engine` command
            // would replay only the messages that were observed by the engine
            // during this run.
            .maybe_store_messages(node_config.debug.engine_api_store.clone());

        let (backfill_client, backfill_factory) =
            (network_client.clone(), ctx.provider_factory().clone());

        /*
        let mut orchestrator = EngineOrchestratorBuilder {
            engine_kind: EngineApiKind::OpStack,
            consensus,
            client: network_client,
            incoming_requests: Box::pin(consensus_engine_stream),
            pipeline,
            pipeline_task_spawner: ctx.task_executor().clone(),
            provider: ctx.provider_factory().clone(),
            blockchain_db: ctx.blockchain_db().clone(),
            pruner,
            payload_builder: ctx.components().payload_builder_handle().clone(),
            payload_validator: engine_validator,
            overlay_manager,
            tree_config: engine_tree_config,
            sync_metrics_tx: ctx.sync_metrics_tx(),
            evm_config: ctx.components().evm_config().clone(),
            runtime: ctx.task_executor().clone(),
        }
        .build_with_backfill(|pipeline, runtime| {
            backfill.build(BackfillContext::new(
                pipeline,
                backfill_client,
                backfill_factory,
                runtime,
            ))
        })?;
        */

        // Build orchestrator.
        let backfill_sync = backfill.build(BackfillContext::new(
            pipeline,
            backfill_client,
            backfill_factory,
            ctx.task_executor().clone(),
        ))?;
        let downloader = BasicBlockDownloader::new(network_client, consensus.clone());
        let persistence_handle = PersistenceHandle::<OpPrimitives>::spawn_service(
            ctx.provider_factory().clone(),
            pruner,
            ctx.sync_metrics_tx(),
        );
        let blockchain_db = ctx.blockchain_db().clone();
        let canonical_in_memory_state = blockchain_db.canonical_in_memory_state();
        let (to_tree_tx, from_tree) = EngineApiTreeHandler::spawn_new(
            blockchain_db,
            consensus,
            engine_validator,
            persistence_handle,
            ctx.components().payload_builder_handle().clone(),
            canonical_in_memory_state,
            overlay_manager,
            engine_tree_config,
            EngineApiKind::OpStack,
            ctx.components().evm_config().clone(),
            ctx.task_executor().clone(),
        );
        let engine_handler = EngineApiRequestHandler::new(to_tree_tx, from_tree);
        let handler =
            EngineHandler::new(engine_handler, downloader, Box::pin(consensus_engine_stream));
        let mut orchestrator = ChainOrchestrator::new(handler, backfill_sync);

        info!(target: "reth::cli", "Consensus engine initialized");

        #[expect(clippy::needless_continue)]
        let events = stream_select!(
            event_sender.new_listener().map(Into::into),
            pipeline_events.map(Into::into),
            ctx.consensus_layer_events(),
            pruner_events.map(Into::into),
            static_file_producer_events.map(Into::into),
        );

        ctx.task_executor().spawn_critical_task(
            "events task",
            node::handle_events(
                Some(Box::new(ctx.components().network().clone())),
                Some(ctx.head().number),
                events,
            ),
        );

        let RpcHandle {
            rpc_server_handles,
            rpc_registry,
            engine_events,
            beacon_engine_handle,
            engine_shutdown: _,
        } = add_ons.launch_add_ons(add_ons_ctx).await?;

        // Create engine shutdown handle
        let (engine_shutdown, shutdown_rx) = EngineShutdown::new();

        // Run consensus engine to completion
        let initial_target = ctx.initial_backfill_target(disabled_stages)?;
        let mut built_payloads = ctx
            .components()
            .payload_builder_handle()
            .subscribe()
            .await
            .map_err(|e| eyre::eyre!("Failed to subscribe to payload builder events: {:?}", e))?
            .into_built_payload_stream()
            .fuse();

        let chainspec = ctx.chain_spec();
        let provider = ctx.blockchain_db().clone();
        let (exit, rx) = oneshot::channel();
        let terminate_after_backfill = ctx.terminate_after_initial_backfill();
        let startup_sync_state_idle = ctx.node_config().debug.startup_sync_state_idle;

        info!(target: "reth::cli", "Starting consensus engine");
        let consensus_engine = move |mut on_graceful_shutdown| async move {
            if let Some(initial_target) = initial_target {
                debug!(target: "reth::cli", %initial_target,  "start backfill sync");
                // network_handle's sync state is already initialized at Syncing
                orchestrator.start_backfill_sync(initial_target);
            } else if startup_sync_state_idle {
                network_handle.update_sync_state(SyncState::Idle);
            }

            let mut res = Ok(());
            let mut shutdown_rx = shutdown_rx.fuse();

            // advance the chain and await payloads built locally to add into the engine api
            // tree handler to prevent re-execution if that block is received as payload from
            // the CL
            loop {
                tokio::select! {
                    event = orchestrator.next() => {
                        let Some(event) = event else { break };
                        debug!(target: "reth::cli", "Event: {event}");
                        match event {
                            ChainEvent::BackfillSyncFinished => {
                                if terminate_after_backfill {
                                    debug!(target: "reth::cli", "Terminating after initial backfill");
                                    break
                                }
                                if startup_sync_state_idle {
                                    network_handle.update_sync_state(SyncState::Idle);
                                }
                            }
                            ChainEvent::BackfillSyncStarted => {
                                network_handle.update_sync_state(SyncState::Syncing);
                            }
                            ChainEvent::FatalError => {
                                error!(target: "reth::cli", "Fatal error in consensus engine");
                                res = Err(eyre::eyre!("Fatal error in consensus engine"));
                                break
                            }
                            ChainEvent::Handler(ev) => {
                                if let Some(head) = ev.canonical_header() {
                                    // Once we're progressing via live sync, we can consider the node is not syncing anymore
                                    network_handle.update_sync_state(SyncState::Idle);
                                    let head_block = Head {
                                        number: head.number(),
                                        hash: head.hash(),
                                        difficulty: head.difficulty(),
                                        timestamp: head.timestamp(),
                                        total_difficulty: chainspec.final_paris_total_difficulty()
                                            .filter(|_| chainspec.is_paris_active_at_block(head.number()))
                                            .unwrap_or_default(),
                                    };
                                    network_handle.update_status(head_block);

                                    let updated = BlockRangeUpdate {
                                        earliest: provider.earliest_block_number().unwrap_or_default(),
                                        latest: head.number(),
                                        latest_hash: head.hash(),
                                    };
                                    network_handle.update_block_range(updated);
                                }
                                event_sender.notify(ev);
                            }
                        }
                    }
                    Some(payload) = built_payloads.next(), if !built_payloads.is_terminated() => {
                        if let Some(executed_block) = payload.executed_block() {
                            debug!(target: "reth::cli", block=?executed_block.recovered_block.num_hash(),  "inserting built payload");
                            orchestrator.handler_mut().handler_mut().on_event(EngineApiRequest::InsertExecutedBlock(executed_block).into());
                        }
                    }
                    shutdown_req = &mut shutdown_rx => {
                        if let Ok(req) = shutdown_req {
                            debug!(target: "reth::cli", "received engine shutdown request");
                            orchestrator.handler_mut().handler_mut().on_event(
                                FromOrchestrator::Terminate { tx: req.done_tx }.into()
                            );
                        }
                    }
                    _guard = &mut on_graceful_shutdown => {
                        // Shutdown signal received.
                        // Send Terminate so the engine OS thread can exit cleanly before we
                        // drop the orchestrator.
                        debug!(target: "reth::cli", "shutdown signal received, terminating engine");
                        let (done_tx, done_rx) = oneshot::channel();
                        orchestrator.handler_mut().handler_mut().on_event(
                            FromOrchestrator::Terminate { tx: done_tx }.into()
                        );
                        let _ = done_rx.await;
                        break;
                    }
                }
            }

            let _ = exit.send(res);
        };
        ctx.task_executor()
            .spawn_critical_with_graceful_shutdown_signal("consensus engine", consensus_engine);

        let engine_events_for_ethstats = engine_events.new_listener();

        let full_node = FullNode {
            evm_config: ctx.components().evm_config().clone(),
            pool: ctx.components().pool().clone(),
            network: ctx.components().network().clone(),
            provider: ctx.node_adapter().provider.clone(),
            payload_builder_handle: ctx.components().payload_builder_handle().clone(),
            task_executor: ctx.task_executor().clone(),
            config: ctx.node_config().clone(),
            data_dir: ctx.data_dir().clone(),
            add_ons_handle: RpcHandle {
                rpc_server_handles,
                rpc_registry,
                engine_events,
                beacon_engine_handle,
                engine_shutdown,
            },
        };
        // Notify on node started
        on_node_started.on_event(FullNode::clone(&full_node))?;

        ctx.spawn_ethstats(engine_events_for_ethstats).await?;

        let handle = NodeHandle {
            node_exit_future: NodeExitFuture::new(async { rx.await? }),
            node: full_node,
        };

        Ok(handle)
    }
}

impl LaunchNode<OpTarget> for AwesomeLauncher {
    type Node = OpNodeHandle;

    type Future = Pin<Box<dyn Future<Output = eyre::Result<Self::Node>> + Send>>;

    fn launch_node(self, target: OpTarget) -> Self::Future {
        Box::pin(self.launch_node(target))
    }
}
