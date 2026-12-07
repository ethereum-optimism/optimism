//! Shared L1 observation with independent per-chain consumers.

use super::{L1WatcherActorError, L1WatcherChain, L1WatcherDerivationClient};
use crate::NodeActor;
use async_trait::async_trait;
use futures::{Stream, StreamExt};
use kona_protocol::BlockInfo;
use kona_providers_alloy::AlloyChainProvider;
use tokio::{sync::watch, task::JoinSet};

#[derive(Debug)]
struct ChainExit {
    chain_id: u64,
    result: Result<(), L1WatcherActorError<BlockInfo>>,
}

/// One L1 block label the watcher follows: the blocks polled at it, and where the latest one is
/// published.
#[derive(Debug)]
pub struct L1Feed<BlockStream> {
    /// The blocks polled at this label, yielded whenever the block changes.
    blocks: BlockStream,
    /// Where the latest block at this label is published. Only the watcher publishes to it.
    latest: watch::Sender<Option<BlockInfo>>,
}

impl<BlockStream> L1Feed<BlockStream> {
    /// Creates a feed that publishes each block polled from `blocks` to `latest`.
    pub const fn new(blocks: BlockStream, latest: watch::Sender<Option<BlockInfo>>) -> Self {
        Self { blocks, latest }
    }
}

impl<BlockStream: Stream<Item = BlockInfo> + Unpin> L1Feed<BlockStream> {
    /// Publishes the next polled block and returns it. Cancel-safe: a block is published in the
    /// same poll that yields it.
    async fn publish_next(&mut self) -> Result<BlockInfo, L1WatcherActorError<BlockInfo>> {
        let block = self.blocks.next().await.ok_or(L1WatcherActorError::StreamEnded)?;
        self.latest.send_replace(Some(block));
        Ok(block)
    }
}

/// The L1 labels the watcher follows. The fields are named so the head, safe and finalized feeds
/// cannot be swapped by position.
#[derive(Debug)]
pub struct L1Feeds<BlockStream> {
    /// The latest L1 block. Chain workers forward it to derivation as the new L1 head.
    pub head: L1Feed<BlockStream>,
    /// The L1 safe block, served as `safe_l1`.
    pub safe: L1Feed<BlockStream>,
    /// The L1 finalized block. Chain workers forward it to derivation, which finalizes L2 blocks
    /// derived from it.
    pub finalized: L1Feed<BlockStream>,
}

/// Observes L1 once, publishes the latest head, safe and finalized blocks, and distributes the
/// head and finality to independent chain workers.
///
/// Head notifications are already allowed to skip blocks. Keeping only the latest observation
/// lets a slow chain catch up without either blocking its peers or growing a queue indefinitely.
/// Workers and their in-flight RPCs are cancelled when the watcher is dropped.
#[derive(Debug)]
pub struct L1WatcherActor<BlockStream, Client>
where
    BlockStream: Stream<Item = BlockInfo> + Unpin + Send,
    Client: L1WatcherDerivationClient,
{
    l1_provider: AlloyChainProvider,
    feeds: L1Feeds<BlockStream>,
    /// Moved into workers on the first step, so construction does not require a runtime.
    chains: Vec<L1WatcherChain<Client>>,
    workers: JoinSet<ChainExit>,
}

impl<BlockStream, Client> L1WatcherActor<BlockStream, Client>
where
    BlockStream: Stream<Item = BlockInfo> + Unpin + Send,
    Client: L1WatcherDerivationClient,
{
    /// Constructs a watcher. Workers are started by the first call to `step`.
    ///
    /// # Panics
    /// Panics when there are no chains to serve.
    pub fn new(
        l1_provider: AlloyChainProvider,
        feeds: L1Feeds<BlockStream>,
        chains: Vec<L1WatcherChain<Client>>,
    ) -> Self {
        assert!(!chains.is_empty(), "the L1 watcher must serve at least one chain");
        Self { l1_provider, feeds, chains, workers: JoinSet::new() }
    }
}

#[async_trait]
impl<BlockStream, Client> NodeActor for L1WatcherActor<BlockStream, Client>
where
    BlockStream: Stream<Item = BlockInfo> + Unpin + Send + 'static,
    Client: L1WatcherDerivationClient + 'static,
{
    type Error = L1WatcherActorError<BlockInfo>;

    async fn step(&mut self) -> Result<(), Self::Error> {
        for chain in self.chains.drain(..) {
            let provider = self.l1_provider.clone();
            let head = self.feeds.head.latest.subscribe();
            let finalized = self.feeds.finalized.latest.subscribe();
            self.workers.spawn(async move {
                let chain_id = chain.chain_id();
                ChainExit { chain_id, result: chain.run(provider, head, finalized).await }
            });
        }
        if self.workers.is_empty() {
            return Err(L1WatcherActorError::StreamEnded);
        }
        tokio::select! {
            result = self.feeds.head.publish_next() => {
                result?;
            }
            // op-node logs each new L1 safe and finalized block at info, too.
            result = self.feeds.safe.publish_next() => {
                let block = result?;
                info!(target: "l1_watcher", number = block.number, hash = %block.hash, "New L1 safe block");
            }
            result = self.feeds.finalized.publish_next() => {
                let block = result?;
                info!(target: "l1_watcher", number = block.number, hash = %block.hash, "New L1 finalized block");
            }
            Some(exit) = self.workers.join_next() => {
                match exit {
                    Ok(exit) => error!(target: "l1_watcher", chain_id = exit.chain_id, result = ?exit.result, "Chain detached from L1 watcher"),
                    Err(err) => error!(target: "l1_watcher", ?err, "L1 chain worker failed"),
                }
                // A dead chain cannot be revived by retrying its closed channels. Detach it;
                // the owning chain supervisor is responsible for rebuilding that chain.
                if self.workers.is_empty() {
                    return Err(L1WatcherActorError::StreamEnded);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
