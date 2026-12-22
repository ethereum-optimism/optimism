//! Metrics for the node service

/// Container for metrics.
#[derive(Debug, Clone)]
pub struct Metrics;

impl Metrics {
    /// Parsed server RPC calls and notifications, by registered method name and request kind.
    pub const RPC_REQUESTS: &str = "kona_node_rpc_requests_total";

    /// Failed server RPC calls, by registered method name and JSON-RPC error code.
    pub const RPC_ERRORS: &str = "kona_node_rpc_errors_total";

    /// Server RPC call duration in seconds, including failed calls.
    pub const RPC_REQUEST_DURATION: &str = "kona_node_rpc_request_duration_seconds";

    /// Identifier for the counter that tracks the number of times the L1 has reorganized.
    pub const L1_REORG_COUNT: &str = "kona_node_l1_reorg_count";

    /// Identifier for the counter that tracks the L1 origin of the derivation pipeline.
    pub const DERIVATION_L1_ORIGIN: &str = "kona_node_derivation_l1_origin";

    /// Identifier for the counter of critical derivation errors (strictly for alerting.)
    pub const DERIVATION_CRITICAL_ERROR: &str = "kona_node_derivation_critical_errors";

    /// Confirmed derived-head persistence attempts, by outcome.
    pub const SAFEDB_DERIVED_HEAD_WRITES: &str = "kona_node_safedb_derived_head_writes_total";

    /// Gauge of failed attempts of the pipeline reset awaiting a retry, zero when none is.
    pub const DERIVATION_PENDING_RESET_ATTEMPTS: &str =
        "kona_node_derivation_pending_reset_attempts";

    /// Failed lookups of the follow source's output at the engine's finalized height, after which
    /// its status is forwarded without checking that its chain contains the engine's finalized
    /// block.
    pub const FOLLOW_SOURCE_FINALITY_LOOKUP_FAILURES: &str =
        "kona_node_follow_source_finality_lookup_failures_total";

    /// Identifier for the counter that tracks sequencer state flags.
    pub const SEQUENCER_STATE: &str = "kona_node_sequencer_state";

    /// Engine API build rejections that can indicate a CL/EL configuration disagreement.
    pub const SEQUENCER_BUILD_REJECTIONS: &str = "kona_node_sequencer_build_rejections_total";

    /// Gauge for the sequencer's attributes builder duration.
    pub const SEQUENCER_ATTRIBUTES_BUILDER_DURATION: &str =
        "kona_node_sequencer_attributes_build_duration";

    /// Gauge for the sequencer's block building start task duration.
    pub const SEQUENCER_BLOCK_BUILDING_START_TASK_DURATION: &str =
        "kona_node_sequencer_block_building_start_task_duration";

    /// Gauge for the sequencer's block building seal task duration.
    pub const SEQUENCER_BLOCK_BUILDING_SEAL_TASK_DURATION: &str =
        "kona_node_sequencer_block_building_seal_task_duration";

    /// Gauge for the sequencer's conductor commitment duration.
    pub const SEQUENCER_CONDUCTOR_COMMITMENT_DURATION: &str =
        "kona_node_sequencer_conductor_commitment_duration";

    /// Total number of transactions of sequenced by sequencer.
    pub const SEQUENCER_TOTAL_TRANSACTIONS_SEQUENCED: &str =
        "kona_node_sequencer_total_transactions_sequenced";

    /// Initializes metrics for the node service.
    ///
    /// This does two things:
    /// * Describes various metrics.
    /// * Initializes metrics to 0 so they can be queried immediately.
    pub fn init() {
        Self::describe();
        Self::zero();
    }

    /// Describes metrics used in [`kona-node-service`][crate].
    pub fn describe() {
        metrics::describe_counter!(Self::RPC_REQUESTS, "Parsed JSON-RPC calls and notifications");
        metrics::describe_counter!(Self::RPC_ERRORS, "Failed JSON-RPC calls");
        metrics::describe_histogram!(
            Self::RPC_REQUEST_DURATION,
            metrics::Unit::Seconds,
            "JSON-RPC call duration, including failed calls"
        );

        // L1 reorg count
        metrics::describe_counter!(Self::L1_REORG_COUNT, metrics::Unit::Count, "L1 reorg count");

        // Derivation L1 origin
        metrics::describe_counter!(Self::DERIVATION_L1_ORIGIN, "Derivation pipeline L1 origin");

        // Derivation critical error
        metrics::describe_counter!(
            Self::DERIVATION_CRITICAL_ERROR,
            "Critical errors in the derivation pipeline"
        );

        metrics::describe_counter!(
            Self::SAFEDB_DERIVED_HEAD_WRITES,
            "Confirmed derived-head persistence attempts by outcome"
        );

        // Derivation pending reset attempts
        metrics::describe_gauge!(
            Self::DERIVATION_PENDING_RESET_ATTEMPTS,
            metrics::Unit::Count,
            "Failed attempts of the derivation pipeline reset awaiting a retry, zero when none is pending"
        );

        // Sequencer state
        metrics::describe_counter!(
            Self::FOLLOW_SOURCE_FINALITY_LOOKUP_FAILURES,
            metrics::Unit::Count,
            "Failed lookups of the follow source's output at the finalized height, whose status was forwarded unchecked"
        );
        metrics::describe_counter!(Self::SEQUENCER_STATE, "Tracks sequencer state flags");

        metrics::describe_counter!(
            Self::SEQUENCER_BUILD_REJECTIONS,
            metrics::Unit::Count,
            "Engine API build rejections that can indicate a CL/EL configuration disagreement"
        );

        // Sequencer attributes builder duration
        metrics::describe_gauge!(
            Self::SEQUENCER_ATTRIBUTES_BUILDER_DURATION,
            "Duration of the sequencer attributes builder"
        );

        // Sequencer block building job duration
        metrics::describe_gauge!(
            Self::SEQUENCER_BLOCK_BUILDING_START_TASK_DURATION,
            "Duration of the sequencer block building start task"
        );

        // Sequencer block building job duration
        metrics::describe_gauge!(
            Self::SEQUENCER_BLOCK_BUILDING_SEAL_TASK_DURATION,
            "Duration of the sequencer block building seal task"
        );

        // Sequencer conductor commitment duration
        metrics::describe_gauge!(
            Self::SEQUENCER_CONDUCTOR_COMMITMENT_DURATION,
            "Duration of the sequencer conductor commitment"
        );

        // Sequencer total transactions sequenced
        metrics::describe_counter!(
            Self::SEQUENCER_TOTAL_TRANSACTIONS_SEQUENCED,
            metrics::Unit::Count,
            "Total count of sequenced transactions"
        );
    }

    /// Initializes metrics to `0` so they can be queried immediately by consumers of prometheus
    /// metrics.
    pub fn zero() {
        // L1 reorg reset count
        metrics::counter!(Self::L1_REORG_COUNT).absolute(0);

        // Derivation critical error
        metrics::counter!(Self::DERIVATION_CRITICAL_ERROR).absolute(0);

        // Derivation pending reset attempts
        metrics::gauge!(Self::DERIVATION_PENDING_RESET_ATTEMPTS).set(0.0);

        // Follow source finality lookup failures
        metrics::counter!(Self::FOLLOW_SOURCE_FINALITY_LOOKUP_FAILURES).absolute(0);

        // Sequencer: reset total transactions sequenced
        metrics::counter!(Self::SEQUENCER_TOTAL_TRANSACTIONS_SEQUENCED).absolute(0);
        metrics::counter!(Self::SEQUENCER_BUILD_REJECTIONS).absolute(0);
    }
}
