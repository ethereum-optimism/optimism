//! Error types for the host binary.

use alloy_rlp::Error as RlpError;
use alloy_transport::TransportError;
use kona_preimage::errors::PreimageOracleError;
use std::array::TryFromSliceError;
use thiserror::Error;

/// Result type for host operations.
pub type Result<T> = std::result::Result<T, HostError>;

/// Error type for host operations.
#[derive(Debug, Error)]
pub enum HostError {
    /// A custom error message.
    #[error("{0}")]
    Custom(String),

    /// Block not found error.
    #[error("Block not found")]
    BlockNotFound,

    /// Precompile not accelerated.
    #[error("Precompile not accelerated")]
    PrecompileNotAccelerated,

    /// Failed precompile execution.
    #[error("Failed precompile execution: {0}")]
    PrecompileExecutionFailed(String),

    /// No rollup config found for chain ID.
    #[error("No rollup config found for chain ID: {0}")]
    NoRollupConfig(u64),

    /// Failed to set key-value pair.
    #[error("Failed to set key-value pair: {0}")]
    KeyValueSetFailed(String),

    /// Failed to convert slice to B256.
    #[error("Failed to convert slice to B256: {0}")]
    B256ConversionFailed(String),

    /// Transport error.
    #[error("Transport error: {0}")]
    Transport(#[from] TransportError),

    /// RLP decoding error.
    #[error("RLP decoding error: {0}")]
    Rlp(#[from] RlpError),

    /// `TryFromSlice` error.
    #[error("TryFromSlice error: {0}")]
    TryFromSlice(#[from] TryFromSliceError),

    /// Serde JSON error.
    #[error("Serde JSON error: {0}")]
    SerdeJson(#[from] serde_json::Error),

    /// `RocksDB` error.
    #[error("RocksDB error: {0}")]
    RocksDb(String),

    /// Preimage oracle error.
    #[error("Preimage oracle error: {0}")]
    PreimageOracle(#[from] PreimageOracleError),

    /// Kona derive error.
    #[error("Kona derive error: {0}")]
    KonaDerive(String),

    /// Kona executor error.
    #[error("Kona executor error: {0}")]
    KonaExecutor(String),

    /// IO error.
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<rocksdb::Error> for HostError {
    fn from(err: rocksdb::Error) -> Self {
        Self::RocksDb(err.to_string())
    }
}

impl From<kona_derive::PipelineError> for HostError {
    fn from(err: kona_derive::PipelineError) -> Self {
        Self::KonaDerive(err.to_string())
    }
}

impl From<kona_executor::ExecutorError> for HostError {
    fn from(err: kona_executor::ExecutorError) -> Self {
        Self::KonaExecutor(err.to_string())
    }
}
