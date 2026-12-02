//! Consolidation: making the safe labels agree with blocks the execution layer already has.
//!
//! The [`ConsolidateTask`] moves the safe labels from one of two inputs:
//!
//! - **Derived** ([`ConsolidateInput::Attributes`]): payload attributes kona derived from L1. When
//!   they match the block the execution layer already has at that height, usually from gossip, the
//!   block becomes safe without being executed again. A mismatch builds the block from the
//!   attributes, which reorgs the unsafe chain.
//! - **Followed** ([`ConsolidateInput::Followed`]): in Light CL mode (`--l2-follow-source`), the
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
//! mode both labels are the same block, since kona verifies no cross-chain messages, unless a
//! cross-chain verifier moves the cross-safe head ([`crate::SafeLabel::Verified`]). In followed
//! mode they differ while an op-supernode source hasn't verified up to its local-safe head yet;
//! there the source's cross-safe head moves the label ([`crate::SafeLabel::Delegated`]).
//!
//! [`derived`] consolidates derived attributes, and [`followed`] consolidates safe heads followed
//! from a source, with the scenarios that decide what the labels become.
//!
//! [interop spec]: https://specs.optimism.io/interop/messaging.html#resolving-cross-chain-safety

mod source_safe_heads;
pub use source_safe_heads::{InconsistentSafeHeadsError, SourceSafeHeads};

mod error;
pub use error::ConsolidateTaskError;

mod task;
pub use task::{ConsolidateInput, ConsolidateTask};

mod derived;
mod followed;

#[cfg(test)]
mod test_helpers;
