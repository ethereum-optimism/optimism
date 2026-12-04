//! A scripted derivation delegate and sync status builder shared by the delegated actor's tests.

use super::SyncStatusSource;
use alloy_eips::BlockNumHash;
use alloy_primitives::B256;
use async_trait::async_trait;
use kona_protocol::{BlockInfo, L2BlockInfo, SyncStatus};
use kona_rpc::OutputResponse;
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, time};

pub(super) type SyncStatusReply = Result<SyncStatus, &'static str>;

/// What a poll with no reply scripted does.
#[derive(Clone, Copy, Debug)]
enum UnscriptedPoll {
    /// Fails like an unreachable delegate, which the actor skips.
    Fails,
    /// Panics, so a test that scripts every poll catches an extra one.
    Panics,
}

/// A block the scripted delegate serves an output at, and the status that output carries, if not
/// the delegate's last reported one.
#[derive(Clone, Debug)]
struct ScriptedBlock {
    hash: B256,
    status: Option<SyncStatus>,
}

/// Answers each poll with the next scripted reply, after its delay. It counts every poll, and
/// separately the polls it answered with a sync status. It serves outputs at the blocks it was
/// given, counts those lookups, and fails a lookup at any other height like a delegate that cannot
/// serve the output. An output carries the status the delegate last reported, as one node's would,
/// unless another status was given for that block, as a different node behind a load balancer would
/// answer.
#[derive(Clone, Debug)]
pub(super) struct ScriptedDelegate {
    answered_polls: watch::Sender<u32>,
    block_lookups: Arc<Mutex<u32>>,
    blocks: Arc<Mutex<HashMap<u64, ScriptedBlock>>>,
    last_status: Arc<Mutex<Option<SyncStatus>>>,
    polls: watch::Sender<u32>,
    replies: Arc<Mutex<VecDeque<(Duration, SyncStatusReply)>>>,
    unscripted_poll: UnscriptedPoll,
}

impl ScriptedDelegate {
    /// A delegate whose every poll must be scripted.
    pub(super) fn strict(replies: impl IntoIterator<Item = SyncStatusReply>) -> Self {
        Self::strict_delayed(replies.into_iter().map(|reply| (Duration::ZERO, reply)))
    }

    /// A delegate whose every poll must be scripted, answering each after the reply's delay.
    pub(super) fn strict_delayed(
        replies: impl IntoIterator<Item = (Duration, SyncStatusReply)>,
    ) -> Self {
        Self::new(replies, UnscriptedPoll::Panics)
    }

    /// A delegate that fails the polls nothing is scripted for, so waits can span them.
    pub(super) fn lenient() -> Self {
        Self::new([], UnscriptedPoll::Fails)
    }

    fn new(
        replies: impl IntoIterator<Item = (Duration, SyncStatusReply)>,
        unscripted_poll: UnscriptedPoll,
    ) -> Self {
        Self {
            answered_polls: watch::Sender::new(0),
            block_lookups: Arc::default(),
            blocks: Arc::default(),
            last_status: Arc::default(),
            polls: watch::Sender::new(0),
            replies: Arc::new(Mutex::new(replies.into_iter().collect())),
            unscripted_poll,
        }
    }

    /// Scripts `status` as the reply to the next unanswered poll.
    pub(super) fn reports(&self, status: SyncStatus) {
        self.replies.lock().unwrap().push_back((Duration::ZERO, Ok(status)));
    }

    /// Makes `block` the delegate's block at its height.
    pub(super) fn has_block(&self, block: BlockNumHash) {
        self.blocks
            .lock()
            .unwrap()
            .insert(block.number, ScriptedBlock { hash: block.hash, status: None });
    }

    /// Makes `block` the delegate's block at its height, with its output carrying `status`, as
    /// another node than the one answering the polls would report.
    pub(super) fn has_block_reporting(&self, block: BlockNumHash, status: SyncStatus) {
        self.blocks
            .lock()
            .unwrap()
            .insert(block.number, ScriptedBlock { hash: block.hash, status: Some(status) });
    }

    /// The number of block hash lookups so far.
    pub(super) fn block_lookups(&self) -> u32 {
        *self.block_lookups.lock().unwrap()
    }

    /// Counts the polls answered with a sync status.
    pub(super) fn answered_polls(&self) -> watch::Receiver<u32> {
        self.answered_polls.subscribe()
    }

    /// Counts every poll, answered or not.
    pub(super) fn polls(&self) -> watch::Receiver<u32> {
        self.polls.subscribe()
    }

    pub(super) fn assert_finished(&self) {
        let unanswered = self.replies.lock().unwrap().len();
        assert_eq!(unanswered, 0, "{unanswered} scripted sync status replies were never polled");
    }
}

#[async_trait]
impl SyncStatusSource for ScriptedDelegate {
    type Error = &'static str;

    async fn sync_status(&self) -> SyncStatusReply {
        self.polls.send_modify(|polls| *polls += 1);
        let scripted = self.replies.lock().unwrap().pop_front();
        let Some((delay, reply)) = scripted else {
            return match self.unscripted_poll {
                UnscriptedPoll::Fails => Err("no sync status scripted"),
                UnscriptedPoll::Panics => panic!("unexpected sync status poll"),
            };
        };
        if !delay.is_zero() {
            time::sleep(delay).await;
        }
        if let Ok(status) = &reply {
            *self.last_status.lock().unwrap() = Some(status.clone());
            self.answered_polls.send_modify(|polls| *polls += 1);
        }
        reply
    }

    async fn output_at_block(&self, number: u64) -> Result<OutputResponse, Self::Error> {
        *self.block_lookups.lock().unwrap() += 1;
        let ScriptedBlock { hash, status } =
            self.blocks.lock().unwrap().get(&number).cloned().ok_or("no output at this height")?;
        let sync_status = status
            .or_else(|| self.last_status.lock().unwrap().clone())
            .ok_or("no sync status reported yet")?;
        Ok(OutputResponse {
            version: B256::ZERO,
            output_root: B256::ZERO,
            block_ref: L2BlockInfo {
                block_info: BlockInfo { hash, number, ..Default::default() },
                ..Default::default()
            },
            withdrawal_storage_root: B256::ZERO,
            state_root: B256::ZERO,
            sync_status,
        })
    }
}

/// A sync status with these labels, its unsafe head at the local-safe head.
pub(super) fn sync_status(
    current_l1: BlockInfo,
    local_safe: L2BlockInfo,
    safe: L2BlockInfo,
    finalized: L2BlockInfo,
) -> SyncStatus {
    SyncStatus {
        current_l1,
        current_l1_finalized: BlockInfo::default(),
        finalized_l1: BlockInfo::default(),
        finalized_l2: finalized,
        head_l1: BlockInfo::default(),
        local_safe_l2: local_safe,
        safe_l1: BlockInfo::default(),
        safe_l2: safe,
        unsafe_l2: local_safe,
    }
}
