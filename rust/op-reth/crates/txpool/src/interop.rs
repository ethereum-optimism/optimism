//! Additional support for pooled interop transactions.

use alloy_consensus::Transaction;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::interop_filter::CROSS_L2_INBOX_ADDRESS;

/// Returns true if the transaction's access list targets `CROSS_L2_INBOX_ADDRESS` with at least
/// one storage key. Detection is intrinsic to the tx, so it also catches interop txs that never
/// went through interop validation (e.g. private or locally-submitted txs).
pub fn is_interop_tx<T>(tx: &T) -> bool
where
    T: Transaction,
{
    tx.access_list()
        .map(|al| {
            al.iter()
                .any(|item| item.address == CROSS_L2_INBOX_ADDRESS && !item.storage_keys.is_empty())
        })
        .unwrap_or(false)
}

/// Shareable interop failsafe gate. The interop filter client writes it; the payload builder reads
/// it to exclude interop txs while it is enabled. Cloning shares the flag, so one handle keeps the
/// writer and reader in sync.
#[derive(Debug, Clone, Default)]
pub struct InteropFailsafe {
    inner: Arc<AtomicBool>,
}

impl InteropFailsafe {
    /// Returns the current failsafe state.
    pub fn enabled(&self) -> bool {
        self.inner.load(Ordering::Acquire)
    }

    /// Sets the failsafe state.
    pub fn set(&self, enabled: bool) {
        self.inner.store(enabled, Ordering::Release);
    }
}

/// Helper trait that allows attaching an interop deadline.
pub trait MaybeInteropTransaction {
    /// Attach an interop deadline
    fn set_interop_deadline(&self, deadline: u64);

    /// Get attached deadline if any.
    fn interop_deadline(&self) -> Option<u64>;

    /// Helper that sets the interop and returns the instance again
    fn with_interop_deadline(self, interop: u64) -> Self
    where
        Self: Sized,
    {
        self.set_interop_deadline(interop);
        self
    }
}

/// The earliest timestamp of a block that can include a transaction the pool holds while
/// `tip_timestamp` is the newest block's.
///
/// A pooled transaction can only land in a later block, and block timestamps strictly increase,
/// so `tip_timestamp + 1` is the tightest lower bound. It never overestimates the including block's
/// timestamp, so the "initiated before included" rule checked against it is at least as strict as
/// the rule checked against that block. The wall clock is not such a bound: a sequencer's blocks
/// can lag real time.
#[inline]
pub const fn earliest_inclusion_timestamp(tip_timestamp: u64) -> u64 {
    tip_timestamp + 1
}

/// Helper to keep track of cross transaction interop validity
/// Checks if provided timestamp fits into tx validation window
#[inline]
pub const fn is_valid_interop(timeout: u64, timestamp: u64) -> bool {
    timestamp < timeout
}

/// Checks if transaction needs revalidation based on offset
#[inline]
pub const fn is_stale_interop(timeout: u64, timestamp: u64, offset: u64) -> bool {
    timestamp + offset > timeout
}
