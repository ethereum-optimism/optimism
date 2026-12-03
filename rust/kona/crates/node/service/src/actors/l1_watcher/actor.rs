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
    pub blocks: BlockStream,
    /// Where the latest block at this label is published.
    pub latest: watch::Sender<Option<BlockInfo>>,
}

impl<BlockStream: Stream<Item = BlockInfo> + Unpin> L1Feed<BlockStream> {
    /// Publishes the next polled block. Cancel-safe: a block is published in the same poll that
    /// yields it.
    async fn publish_next(&mut self) -> Result<(), L1WatcherActorError<BlockInfo>> {
        let block = self.blocks.next().await.ok_or(L1WatcherActorError::StreamEnded)?;
        self.latest.send_replace(Some(block));
        Ok(())
    }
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
    head: L1Feed<BlockStream>,
    safe: L1Feed<BlockStream>,
    finalized: L1Feed<BlockStream>,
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
        head: L1Feed<BlockStream>,
        safe: L1Feed<BlockStream>,
        finalized: L1Feed<BlockStream>,
        chains: Vec<L1WatcherChain<Client>>,
    ) -> Self {
        assert!(!chains.is_empty(), "the L1 watcher must serve at least one chain");
        Self { l1_provider, head, safe, finalized, chains, workers: JoinSet::new() }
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
            let head = self.head.latest.subscribe();
            let finalized = self.finalized.latest.subscribe();
            self.workers.spawn(async move {
                let chain_id = chain.chain_id();
                ChainExit { chain_id, result: chain.run(provider, head, finalized).await }
            });
        }
        if self.workers.is_empty() {
            return Err(L1WatcherActorError::StreamEnded);
        }
        tokio::select! {
            result = self.head.publish_next() => result?,
            result = self.safe.publish_next() => result?,
            result = self.finalized.publish_next() => result?,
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
