use alloy_json_rpc::RpcError;
use core::error;
use op_alloy_rpc_types::SuperchainDAError;

/// Dedicated JSON-RPC error code emitted by the op-interop-filter server when its failsafe is
/// active. Detection relies on this code; the filter must emit it (a prerequisite server change).
const FAILSAFE_ENABLED_CODE: i32 = -320602;

/// Standard JSON-RPC "internal error" code. Treated as a non-response (transport-class), not a
/// definitive rejection, because it signals a filter-internal failure rather than a verdict.
const JSON_RPC_INTERNAL_ERROR_CODE: i32 = -32603;

/// Filter codes meaning "this node does not have the data yet", as opposed to a verdict that the
/// entry is invalid. These are soft, non-response failures: a node that has not caught up is
/// ignored as long as the quorum is met by other nodes. A healthy filter returns
/// `OUT_OF_SCOPE_CODE` while it has not yet ingested or cross-validated the initiating message.
///
/// `FUTURE_DATA_CODE` and `OUT_OF_SCOPE_CODE` are also [`SuperchainDAError`] variants, so this
/// check must run before the `SuperchainDAError` mapping; `UNINITIALIZED_CODE` is not in that enum
/// and needs the raw check.
const FUTURE_DATA_CODE: i32 = -321401;
const UNINITIALIZED_CODE: i32 = -320400;
const OUT_OF_SCOPE_CODE: i32 = -321100;

/// How old (in seconds, initiating message to executing timestamp) a message can be while a
/// "not yet available" answer still means the filter simply has not caught up to it. Covers a few
/// blocks of the slowest chain plus filter ingestion and cross-validation delay. Older messages
/// that are still unavailable mean the filter has fallen behind.
pub(crate) const TOO_RECENT_WINDOW_SECS: u64 = 12;

/// Why a quorum check failed: the most severe non-response among the endpoints that did not return
/// a verdict. Variants are ordered least to most severe; the aggregator keeps the maximum, so
/// [`TooRecent`](Self::TooRecent) is reported only when every non-response was a healthy filter
/// that had not yet seen a fresh message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoQuorumCause {
    /// The initiating message is newer than what the filter has ingested or cross-validated, and
    /// is within [`TOO_RECENT_WINDOW_SECS`]. Expected for a promptly relayed message.
    TooRecent,
    /// The filter has not yet ingested or cross-validated a message older than
    /// [`TOO_RECENT_WINDOW_SECS`]: its ingestion or cross-validation has fallen behind.
    FilterBehind,
    /// The filter has not finished initializing.
    NotReady,
    /// The request to the endpoint timed out.
    Timeout,
    /// Transport failure or a filter-internal error.
    Unavailable,
}

impl NoQuorumCause {
    /// Stable label value, used for the `reason` label of `rejected_no_quorum` decisions.
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::TooRecent => "too_recent",
            Self::FilterBehind => "filter_behind",
            Self::NotReady => "not_ready",
            Self::Timeout => "timeout",
            Self::Unavailable => "unavailable",
        }
    }
}

impl core::fmt::Display for NoQuorumCause {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Starts the message of every definitive rejection. RPC clients such as op-service/txinclude
/// match it to stop resubmitting a transaction, so it must not change.
const DEFINITIVE_REJECTION_PREFIX: &str = "interop filter rejected access list";

/// Failures occurring during validation of inbox entries.
#[derive(thiserror::Error, Debug)]
pub enum InteropTxValidatorError {
    /// Inbox entry validation against the interop filter took longer than allowed.
    #[error("inbox entry validation timed out, timeout: {0} secs")]
    Timeout(u64),

    /// Message does not satisfy validation requirements
    #[error("{DEFINITIVE_REJECTION_PREFIX}: {0}")]
    InvalidEntry(SuperchainDAError),

    /// The filter returned a JSON-RPC error response rejecting the access list that is not one of
    /// the known [`SuperchainDAError`] codes (e.g. a generic `-32602` "failed to parse access
    /// entry"). This is still a definitive rejection — only transport failures are non-responses.
    /// The original code and message are preserved so the real reason propagates to the caller.
    #[error("{DEFINITIVE_REJECTION_PREFIX} (code {code}): {message}")]
    Rejected {
        /// The JSON-RPC error code returned by the filter.
        code: i32,
        /// The JSON-RPC error message returned by the filter.
        message: String,
    },

    /// An endpoint reported that its failsafe is active. Failsafe on any endpoint is a hard
    /// rejection: a message must never be accepted while any reachable endpoint is in failsafe.
    #[error("interop filter failsafe enabled")]
    FailsafeEnabled,

    /// An endpoint does not yet have the data needed to decide (it is out of sync). This is a soft
    /// failure, not a verdict: it counts as a non-response, so a single out-of-sync node is
    /// ignored as long as the quorum is met by other nodes. It is neither a definitive invalid nor
    /// a failsafe.
    #[error("interop filter data not yet available (code {code})")]
    DataUnavailable {
        /// The JSON-RPC error code indicating the data is not yet available.
        code: i32,
    },

    /// Not enough endpoints returned a definitive verdict to satisfy the configured quorum.
    /// Produced only by the multi-endpoint aggregator; never fed back into the classifier.
    #[error(
        "interop quorum not reached: {received} definitive responses, {required} required ({cause})"
    )]
    QuorumNotReached {
        /// Number of definitive verdicts (valid + invalid) collected.
        received: usize,
        /// Number of definitive verdicts required to decide.
        required: usize,
        /// The most severe reason an endpoint did not return a verdict.
        cause: NoQuorumCause,
    },

    /// The endpoints that responded definitively disagreed on the verdict.
    /// Produced only by the multi-endpoint aggregator; never fed back into the classifier.
    #[error("interop endpoints disagreed: {valid} valid, {invalid} invalid")]
    Disagreement {
        /// Number of endpoints that returned a valid verdict.
        valid: usize,
        /// Number of endpoints that returned a definitive invalid verdict.
        invalid: usize,
    },

    /// Catch-all variant.
    #[error("interop filter server error: {0}")]
    Other(Box<dyn error::Error + Send + Sync>),
}

impl InteropTxValidatorError {
    /// Returns `true` if this error represents a definitive validation rejection from an
    /// endpoint (i.e. a verdict that counts toward quorum). Transport errors, timeouts, and
    /// the aggregator's own outcomes are not definitive rejections.
    pub const fn is_definitive_invalid(&self) -> bool {
        matches!(self, Self::InvalidEntry(_) | Self::Rejected { .. })
    }

    /// Returns `true` if this error represents an endpoint reporting that its failsafe is active.
    pub const fn is_failsafe(&self) -> bool {
        matches!(self, Self::FailsafeEnabled)
    }

    /// Returns `true` if the endpoint answered that the initiating message's timestamp is newer
    /// than what it has ingested or cross-validated. A healthy filter answers this for any recent
    /// message.
    pub const fn is_message_too_recent(&self) -> bool {
        matches!(self, Self::DataUnavailable { code: OUT_OF_SCOPE_CODE })
    }

    /// Classifies a non-response for [`QuorumNotReached`](Self::QuorumNotReached).
    ///
    /// The filter answers "not yet available" both for a message it has not caught up to and for
    /// one it should have ingested long ago, so the answer alone cannot tell a healthy filter
    /// from a lagging one. `message_age` (seconds from the newest initiating message to the
    /// executing timestamp, `None` if it could not be decoded) separates the two: within
    /// [`TOO_RECENT_WINDOW_SECS`] the message is simply fresh, beyond it the filter is behind.
    pub(crate) const fn no_quorum_cause(&self, message_age: Option<u64>) -> NoQuorumCause {
        match self {
            Self::Timeout(_) => NoQuorumCause::Timeout,
            Self::DataUnavailable { code: UNINITIALIZED_CODE } => NoQuorumCause::NotReady,
            Self::DataUnavailable { .. } => match message_age {
                Some(age) if age <= TOO_RECENT_WINDOW_SECS => NoQuorumCause::TooRecent,
                _ => NoQuorumCause::FilterBehind,
            },
            _ => NoQuorumCause::Unavailable,
        }
    }

    /// Returns a new instance of [`Other`](Self::Other) error variant.
    pub fn other<E>(err: E) -> Self
    where
        E: error::Error + Send + Sync + 'static,
    {
        Self::Other(Box::new(err))
    }

    /// Classifies a JSON-RPC error from the interop filter.
    ///
    /// Any error *response* from the filter is a definitive rejection verdict — the filter
    /// evaluated the request and refused it — except failsafe, the codes meaning the filter does
    /// not have the data yet, and a JSON-RPC internal error (`-32603`), which signals a
    /// filter-internal failure rather than a verdict.
    ///
    /// - failsafe code (`-320602`) → [`FailsafeEnabled`](Self::FailsafeEnabled)
    /// - data-not-yet-available code (`-321401` / `-320400` / `-321100`) →
    ///   [`DataUnavailable`](Self::DataUnavailable) (soft, non-response)
    /// - known [`SuperchainDAError`] code → [`InvalidEntry`](Self::InvalidEntry)
    /// - internal error (`-32603`) → [`Other`](Self::Other) (non-response)
    /// - any other error response → [`Rejected`](Self::Rejected), preserving code + message
    /// - no error response (transport) → [`Other`](Self::Other) (non-response)
    pub fn from_json_rpc<E>(err: RpcError<E>) -> Self
    where
        E: error::Error + Send + Sync + 'static,
    {
        let Some(error_payload) = err.as_error_resp() else {
            // No error response: a transport-level failure, treated as a non-response.
            return Self::Other(Box::new(err));
        };
        let code = error_payload.code as i32;

        // The filter emits a dedicated code for failsafe rejections. Detect by code only;
        // never match on the message text.
        if code == FAILSAFE_ENABLED_CODE {
            return Self::FailsafeEnabled;
        }

        // An out-of-sync node that does not have the data yet is a soft, non-response failure.
        // Must precede the `SuperchainDAError` mapping because `FUTURE_DATA_CODE` and
        // `OUT_OF_SCOPE_CODE` are among its variants but should be treated as soft, not as a
        // definitive invalid.
        if code == FUTURE_DATA_CODE || code == UNINITIALIZED_CODE || code == OUT_OF_SCOPE_CODE {
            return Self::DataUnavailable { code };
        }

        // Known structured rejection codes map to the typed variant.
        if let Ok(invalid_entry) = SuperchainDAError::try_from(code) {
            return Self::InvalidEntry(invalid_entry);
        }

        // A JSON-RPC internal error is a filter-internal failure, not a verdict — non-response.
        if code == JSON_RPC_INTERNAL_ERROR_CODE {
            return Self::Other(Box::new(err));
        }

        // Any other error response is a definitive rejection; preserve the real code + message.
        Self::Rejected { code, message: error_payload.message.to_string() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_json_rpc::ErrorPayload;
    use rstest::rstest;

    /// A filter that has not caught up to a message has no verdict on it. Treating its answer as
    /// a verdict would evict the transaction from the pool and stop clients from resubmitting it.
    #[rstest]
    #[case::future_data(-321401)]
    #[case::uninitialized(-320400)]
    #[case::out_of_scope(-321100)]
    fn filter_lag_is_not_a_verdict(#[case] code: i64) {
        let err = InteropTxValidatorError::from_json_rpc(RpcError::<std::io::Error>::err_resp(
            ErrorPayload { code, message: "not yet".into(), data: None },
        ));
        assert!(
            matches!(err, InteropTxValidatorError::DataUnavailable { code: c } if i64::from(c) == code),
            "got {err:?}"
        );
    }

    /// RPC clients see only the message, and match this exact text.
    #[rstest]
    #[case::invalid_entry(InteropTxValidatorError::InvalidEntry(
        SuperchainDAError::ConflictingData
    ))]
    #[case::rejected(InteropTxValidatorError::Rejected { code: -32602, message: "bad entry".into() })]
    #[case::failsafe(InteropTxValidatorError::FailsafeEnabled)]
    #[case::quorum_not_reached(InteropTxValidatorError::QuorumNotReached {
        received: 0,
        required: 1,
        cause: NoQuorumCause::Unavailable,
    })]
    fn message_prefix_marks_definitive_rejections(#[case] err: InteropTxValidatorError) {
        assert_eq!(
            err.to_string().starts_with("interop filter rejected access list"),
            err.is_definitive_invalid()
        );
    }
}
