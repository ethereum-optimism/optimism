//! OP Stack execution on [evm2](https://github.com/alloy-rs/evm2).
//!
//! The crate defines the OP EVM type family [`OpEvmTypes`]: the fork identifier [`OpSpecId`], the
//! transaction type [`OpTx`], the transaction handlers of each fork ([`op_tx_registry`]), the
//! precompiles of each fork ([`op_precompiles`]) and the L1 fee parameters [`L1BlockInfo`] that
//! the EVM keeps in its extension state. [`mod@env`] builds the EVM of a block, and
//! [`OpBlockExecutor`] executes the transactions of the block on it.
//!
//! # Features
//!
//! - `std` (default): the standard library. Build with `default-features = false` for `no_std`.
//! - `engine`: the EVM environment of an engine API payload, `OpEvmEnv::for_payload`.
//! - The default crypto backends of the precompiles are pure Rust. The native backends of `evm2`
//!   are opt-in, each under the feature of the same name: `secp256k1`, `blst`, `c-kzg`, `gmp` and
//!   `p256-aws-lc-rs`, with `portable` for portable builds of `blst` and `c-kzg`. `native-crypto`
//!   enables them all. BN254 always runs on the pure-Rust backend.
#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]

extern crate alloc;

pub mod block;
pub mod constants;
pub mod env;
mod evm;
mod fast_lz;
pub mod handler;
pub mod l1block;
pub mod post_exec;
pub mod precompiles;
pub mod result;
pub mod spec;
#[cfg(test)]
mod test_utils;
pub mod transaction;

pub use block::{
    OpBlockExecutionCtx, OpBlockExecutionError, OpBlockExecutor, OpTransactionResultWithState,
    is_invalid_payload_error,
};
pub use env::{NextBlockEnvAttributes, OpEvmEnv};
pub use evm::{OpEvm, OpEvmExt, OpEvmTypes, OpTxResult, OpVersion, op_evm};
pub use handler::{PaymentOverflow, op_tx_registry};
pub use l1block::L1BlockInfo;
pub use post_exec::{PostExecMode, RefundObserver};
pub use precompiles::{OpPrecompileCache, op_precompile_map, op_precompiles};
pub use result::{DepositFailure, OpTxResultExt};
pub use spec::OpSpecId;
pub use transaction::{AsOpTx, OpTx, OpTypedTx};
