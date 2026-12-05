//! The API between the OP engine tree and the rest of the node.
//!
//! [`OpRequest`] and [`OpEvent`] replace reth's `EngineApiRequest` and `EngineApiEvent`.
//! [`OpRequestHandler`] sits between the orchestrator and the [`OpTreeHandler`].

#![cfg_attr(not(test), warn(unused_crate_dependencies))]

use crossbeam_channel::{Receiver, Sender, bounded};
use reth_engine_primitives::ConsensusEngineEvent;
use reth_engine_tree::{
    backfill::BackfillAction,
    chain::HandlerEvent,
    engine::{DownloadRequest, EngineRequestHandler, FromEngine, RequestHandlerEvent},
};
use reth_optimism_primitives::{OpBlock, OpPrimitives};
use reth_tasks::{spawn_os_thread, utils::increase_thread_priority};
use std::task::{Context, Poll, ready};
use tokio::sync::mpsc;

/// A request from the rest of the node to the [`OpTreeHandler`].
#[derive(Debug)]
pub enum OpRequest {
    PostUnsafePayload,
    StartSequencing,
    StopSequencing,
}

/// An event from the [`OpTreeHandler`] to the rest of the node.
#[derive(Debug)]
pub enum OpEvent {
    /// Backfill action is needed.
    BackfillAction(BackfillAction),
    /// Block download is needed.
    Download(DownloadRequest),
}

/// Forwards [`OpRequest`]s to the [`OpTreeHandler`] and turns its [`OpEvent`]s into handler
/// events for the orchestrator.
#[derive(Debug)]
pub struct OpRequestHandler {
    /// Channel to the [`OpTreeHandler`].
    to_tree: Sender<FromEngine<OpRequest, OpBlock>>,
    /// Events from the [`OpTreeHandler`].
    from_tree: mpsc::UnboundedReceiver<OpEvent>,
}

impl OpRequestHandler {
    /// Creates a handler from the [`OpTreeHandler`]'s request sender and event receiver.
    pub const fn new(
        to_tree: Sender<FromEngine<OpRequest, OpBlock>>,
        from_tree: mpsc::UnboundedReceiver<OpEvent>,
    ) -> Self {
        Self { to_tree, from_tree }
    }
}

impl EngineRequestHandler for OpRequestHandler {
    type Event = ConsensusEngineEvent<OpPrimitives>;
    type Request = OpRequest;
    type Block = OpBlock;

    fn on_event(&mut self, event: FromEngine<Self::Request, Self::Block>) {
        // Ignore the error: a closed tree surfaces as a fatal error in `poll`.
        let _ = self.to_tree.send(event);
    }

    fn poll(&mut self, cx: &mut Context<'_>) -> Poll<RequestHandlerEvent<Self::Event>> {
        let Some(ev) = ready!(self.from_tree.poll_recv(cx)) else {
            return Poll::Ready(RequestHandlerEvent::HandlerEvent(HandlerEvent::FatalError));
        };

        // TODO: map the consensus events once `OpEvent` has them, like upstream's
        // `BeaconConsensus(ev)` -> `HandlerEvent::Event(ev)`.
        let ev = match ev {
            OpEvent::BackfillAction(action) => {
                RequestHandlerEvent::HandlerEvent(HandlerEvent::BackfillAction(action))
            }
            OpEvent::Download(request) => RequestHandlerEvent::Download(request),
        };
        Poll::Ready(ev)
    }
}

/// Executes OP Stack blocks and maintains the canonical chain.
#[derive(Debug)]
pub struct OpTreeHandler {
    to_handler: mpsc::UnboundedSender<OpEvent>,
    from_handler: Receiver<FromEngine<OpRequest, OpBlock>>,
}

impl OpTreeHandler {
    /// Spawns the tree on its own thread and returns the handler that talks to it.
    pub fn spawn() -> OpRequestHandler {
        let (to_handler, from_tree) = mpsc::unbounded_channel(); // TODO: possibility for OOM.
        let (to_tree, from_handler) = bounded(1);

        let tree = Self { to_handler: to_handler, from_handler: from_handler };
        spawn_os_thread("op-engine", || {
            increase_thread_priority();
            tree.run()
        });
        OpRequestHandler { to_tree: to_tree, from_tree: from_tree }
    }

    /// Runs the tree until its request channel closes.
    fn run(self) {
        todo!()
    }
}
