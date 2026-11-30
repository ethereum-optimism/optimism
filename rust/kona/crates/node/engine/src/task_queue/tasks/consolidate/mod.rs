//! Consolidation: making the safe labels agree with blocks the execution layer already has.
//!
//! The [`ConsolidateTask`] moves the safe labels from one of two inputs:
//!
//! - **Derived** ([`ConsolidateInput::Attributes`]): payload attributes kona derived from L1. When
//!   they match the block the execution layer already has at that height, usually from gossip, the
//!   block becomes safe without being executed again. A mismatch builds the block from the
//!   attributes, which reorgs the unsafe chain.
//! - **Followed** ([`ConsolidateInput::Delegated`]): in Light CL mode (`--l2-follow-source`), the
//!   safe heads a source CL reports through `optimism_syncStatus`. The follower derives nothing
//!   itself: it reads no batch data from L1, and takes from the source which blocks are safe. It
//!   also checks no cross-chain messages, so under interop the source must be an op-supernode.
//!
//! Both modes keep two safe labels. A block is *local-safe* once it is derived from L1 batch data,
//! and *cross-safe* once its cross-chain dependencies are cross-safe too ([interop spec]). The
//! execution layer holds the chain itself, but of the two safe labels kona only passes it the
//! cross-safe head, as its safe block: one that only an L1 reorg can revert, while a local-safe
//! block can still be replaced if its messages turn out invalid. The batcher reads the
//! local-safe head from `optimism_syncStatus` to know which blocks are already on L1. In derived
//! mode both labels are the same block, since kona verifies no cross-chain messages. In followed
//! mode they differ while an op-supernode source hasn't verified up to its local-safe head yet.
//!
//! # Followed safe heads
//!
//! | Letter | Meaning |
//! |---|---|
//! | `U`, `LS`, `CS`, `F` | the follower's unsafe, local-safe, cross-safe and finalized heads |
//! | `LS'`, `CS'` | the source's local-safe and cross-safe heads ([`DelegatedSafeHeads`]) |
//! | `E` | the execution layer accepted the heads kona last sent it |
//!
//! kona sends `U`, `CS` and `F` to the execution layer together, as one update. If the execution
//! layer has `U`, it checks that `CS` and `F` are on `U`'s chain, and accepts or refuses the
//! update. If it doesn't have `U` yet, it answers that it is syncing, and checks nothing. Once it
//! has synced, it moves its head to `U`, but discards a `CS` or `F` that isn't on `U`'s chain,
//! without telling kona. kona only finds out when it sends the same heads again, and the execution
//! layer refuses them. kona sends its heads with every report, even when nothing changed, except
//! when the source is behind and no label changes.
//!
//! `CS` is [`safe_head`](crate::EngineSyncState::safe_head). The follower's chain is `U` and its
//! ancestors. To compare a source head with it, kona needs the follower's block at that height, but
//! it holds only its labels. Of those, only `U` and `F` are sure to be on the follower's chain: `U`
//! is its head, and `F` can't change. `LS` and `CS` can sit on a fork the chain has left. At any
//! other height kona asks the execution layer, but only while `E` holds and at or below `U`:
//! otherwise the execution layer's chain may predate a sync.
//!
//! Before the task runs, the derivation actor has checked the source's status: `CS'` is at or
//! below `LS'`, and `LS'` itself at the same height. The source's finalized head is at or below
//! `CS'` and not behind `F`. The L1 blocks the source's heads were built on, and the one its
//! derivation has reached, are on the follower's own L1 chain, so both worked from the same L1.
//!
//! The follower's labels are in order, `F ≤ CS ≤ LS ≤ U`, unless gossip brings blocks the sequencer
//! rebuilt below the safe labels. It does that only when the batches behind them are gone, after an
//! L1 reorg or when interop replaces a block, and the source soon reports the same change. Until
//! then, kona compares `LS'` with `U` only, ignoring `LS`.
//!
//! Where kona can't tell whether the two chains agree, it may send a `CS` that isn't an ancestor of
//! `U`. The execution layer doesn't reorg to it, since only `U` decides its chain, but refuses the
//! update, if need be only after syncing, as above. kona then resets its engine: it rebuilds its
//! labels from the execution layer's chain, keeping `F`, taking `U` from the execution layer's
//! head, and setting `LS` and `CS` to the highest block whose L1 origin is more than a sequencing
//! window older than `U`'s, or `F`.
//!
//! Apart from a reset, `LS` and `CS` are heads the source reported earlier. The reset's block sits
//! below what a caught-up source reports, so the next report moves both labels up.
//!
//! The diagrams have one column per height. Both chains share `F`, and the same column on both is
//! the same block until the source's chain leaves with `\`. `·` marks blocks the follower can't
//! see. A scenario with variants has a row for the source in each, with the variant on the right.
//!
//! Several rows end in a **reorg**: the source's chain left the follower's, after an L1 reorg on
//! the source, interop replacing a block with a deposits-only one, or the sequencer rebuilding
//! blocks that the source derived differently. A reorg moves `U` and `LS` to `LS'`, and `CS` to
//! `CS'` even when lower, since the old `CS` may be on the abandoned chain (`F` if `CS'` is below
//! it). Blocks above `LS'` are dropped, and gossip or execution-layer sync brings the tip back.
//!
//! ## 1. The source is at or ahead of `U`
//!
//! Gossip lags or is down, or the follower just started.
//!
//! ```text
//! height    5    12   14   15   18   20   21   25
//! follower ─F────CS───o────LS───o────U
//! source   ─F────o────CS'──o────o────LS'              LS' is U
//! source   ─F────o────CS'──o────o────o────LS'         LS' right after U
//! source   ─F·········CS'······················LS'    LS' further up
//! source   ─F────o────CS'──o────o
//!                                \
//!                                 ───LS'              another block at U
//! ```
//!
//! An `LS'` whose parent is `U` extends the follower's chain. Further up, kona can't see the blocks
//! in between, or whether they build on the follower's chain.
//!
//! | Row | kona finds | The labels become |
//! |---|---|---|
//! | 1a | `LS'` is `U` | `U = LS = LS'`; `CS = CS'` if higher |
//! | 1b | `LS'`'s parent is `U` | same as above |
//! | 1c | another block at `U`'s height | reorg |
//! | 1d | further up | `U = LS = LS'`; `CS = CS'` |
//! | 1e | right after `U`'s height, with another parent | same as above, for now |
//!
//! In 1d and 1e, `LS'` becomes the sync target, and a lower `CS'` would move the safe label
//! back. While `E` holds, kona keeps `CS` instead, assuming the source's cross-safe head only lags,
//! and the execution layer refuses `CS` later if the source's chain doesn't contain it. Without
//! `E`, kona can't tell whether `CS` is on its own chain, so it takes `CS'`.
//!
//! 1e is subject to change. A parent other than `U` shows that the source's chain left
//! the follower's at or below `U`, but kona doesn't use that yet. It should be a reorg.
//!
//! ## 2. Gossip is ahead of the source: `LS ≤ LS' < U`
//!
//! The normal case: the sequencer gossips blocks before it batches them. While the follower's
//! execution layer is still syncing to `U`, it can't show the follower's block at `LS'`'s height.
//!
//! ```text
//! height    5    12   14   15   18   20
//! follower ─F────CS───o────LS───o────U
//! source   ─F────o────CS'──o────LS'         same chain
//! source   ─F────o
//!                 \
//!                  ───CS'──o────LS'         forked
//! ```
//!
//! | Row | kona finds at `LS'`'s height in the execution layer | The labels become |
//! |---|---|---|
//! | 2a | `LS'` | `U` kept; `LS = LS'`; `CS = CS'` if higher |
//! | 2b | no block yet | same as above |
//! | 2c | another block, without `E` | same as above |
//! | 2d | another block, while `E` holds | reorg |
//!
//! In 2c, another block doesn't show that the chains differ: it may be from the chain the
//! execution layer had before its sync. In 2b and 2c, `CS'` may not be on the follower's chain
//! either. The execution layer then refuses it once it has `U`, and kona resets.
//!
//! ## 3. The source is behind: `LS' < LS`
//!
//! It restarted, or a load balancer switched to a lagging backend.
//!
//! ```text
//! height    5    8    10   12   15   20
//! follower ─F────o────o────CS───LS───U
//! source   ─F────CS'──LS'                   same chain
//! source   ─F────o
//!                 \
//!                  ───CS'──LS'              forked
//! ```
//!
//! | Row | kona finds at `LS'`'s height in the execution layer | The labels become |
//! |---|---|---|
//! | 3a | `LS'`, while `E` holds | `U`, `LS` kept; `CS = CS'` if higher |
//! | 3b | no block, while `E` holds | same as above |
//! | 3c | nothing: without `E`, kona doesn't ask | same as above |
//! | 3d | another block, while `E` holds | reorg |
//!
//! In 3b, the block is missing because the execution layer crashed before saving it. In 3b and
//! 3c, `CS'` may not be on the follower's chain either. The execution layer then refuses it once
//! it has `U`, and kona resets. When no label changes, kona sends nothing.
//!
//! ## Defensive checks
//!
//! Three more checks only matter when something has already gone wrong. Normally `CS'` is an
//! ancestor of `LS'`, so whenever `LS'` is on the follower's chain, `CS'` is too, and so is `CS`.
//! Both source heads are also at or above `F`, which the derivation actor checks.
//!
//! - **D1.** The source's `CS'` isn't on the chain of its `LS'`, which only a faulty source
//!   reports. kona notices when `LS'` is on the follower's chain but the follower's block at
//!   `CS'`'s height is a different one. It then keeps `CS`, rather than move it off its own chain.
//! - **D2.** `CS` sits on a fork the follower's chain has left, e.g. after gossip moved `U` to
//!   another branch. kona notices when the follower's block at `CS`'s height is `CS'`, not `CS`. It
//!   then moves `CS` to `CS'`, back onto its own chain.
//! - **D3.** A source head is below `F`, or another block at `F`'s height, because `F` moved after
//!   the actor's check, or the source is faulty. kona then skips the report for such an `LS'`, and
//!   keeps `CS` for such a `CS'`. A reorg can't keep `CS`: it moves `CS` to `F` when `CS'` is below
//!   it, and skips the report when `CS'` conflicts with `F`.
//!
//! [interop spec]: https://specs.optimism.io/interop/messaging.html#resolving-cross-chain-safety

mod delegated_safe_heads;
pub use delegated_safe_heads::{DelegatedSafeHeads, InconsistentSafeHeadsError};

mod error;
pub use error::ConsolidateTaskError;

mod task;
pub use task::{ConsolidateInput, ConsolidateTask};
