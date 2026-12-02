//! Flags that allow overriding derived values.

use clap::Parser;
use kona_genesis::RollupConfig;

/// Override Flags.
#[derive(Parser, Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverrideArgs {
    /// Manually specify the timestamp for the Canyon fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.canyon",
        global = true,
        env = "KONA_NODE_OVERRIDE_CANYON"
    )]
    pub canyon_override: Option<u64>,
    /// Manually specify the timestamp for the Delta fork, overriding the bundled setting.
    #[arg(long, visible_alias = "override.delta", global = true, env = "KONA_NODE_OVERRIDE_DELTA")]
    pub delta_override: Option<u64>,
    /// Manually specify the timestamp for the Ecotone fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.ecotone",
        global = true,
        env = "KONA_NODE_OVERRIDE_ECOTONE"
    )]
    pub ecotone_override: Option<u64>,
    /// Manually specify the timestamp for the Fjord fork, overriding the bundled setting.
    #[arg(long, visible_alias = "override.fjord", global = true, env = "KONA_NODE_OVERRIDE_FJORD")]
    pub fjord_override: Option<u64>,
    /// Manually specify the timestamp for the Granite fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.granite",
        global = true,
        env = "KONA_NODE_OVERRIDE_GRANITE"
    )]
    pub granite_override: Option<u64>,
    /// Manually specify the timestamp for the Holocene fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.holocene",
        global = true,
        env = "KONA_NODE_OVERRIDE_HOLOCENE"
    )]
    pub holocene_override: Option<u64>,
    /// Manually specify the timestamp for the Isthmus fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.isthmus",
        global = true,
        env = "KONA_NODE_OVERRIDE_ISTHMUS"
    )]
    pub isthmus_override: Option<u64>,
    /// Manually specify the timestamp for the Jovian fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.jovian",
        global = true,
        env = "KONA_NODE_OVERRIDE_JOVIAN"
    )]
    pub jovian_override: Option<u64>,
    /// Manually specify the timestamp for the Karst fork, overriding the bundled setting.
    #[arg(long, visible_alias = "override.karst", global = true, env = "KONA_NODE_OVERRIDE_KARST")]
    pub karst_override: Option<u64>,
    /// Manually specify the timestamp for the pectra blob schedule, overriding the bundled
    /// setting.
    #[arg(
        long,
        visible_alias = "override.pectrablobschedule",
        global = true,
        env = "KONA_NODE_OVERRIDE_PECTRA_BLOB_SCHEDULE"
    )]
    pub pectra_blob_schedule_override: Option<u64>,
    /// Manually specify the timestamp for the Lagoon fork, overriding the bundled setting.
    #[arg(
        long,
        visible_alias = "override.lagoon",
        global = true,
        env = "KONA_NODE_OVERRIDE_LAGOON"
    )]
    pub lagoon_override: Option<u64>,
    /// Manually set `keep_karst_upgrade_gas`, overriding the bundled setting. When true, the Karst
    /// activation block's one-time upgrade gas is kept on every later block (for chains that
    /// activated Karst with the leak baked into their history). As with op-node's flag, a value
    /// must be joined with `=`, the flag alone means true, and `1`/`0` work as well as
    /// `true`/`false`.
    #[arg(
        long,
        visible_alias = "override.keep-karst-upgrade-gas",
        global = true,
        env = "KONA_NODE_OVERRIDE_KEEP_KARST_UPGRADE_GAS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    pub keep_karst_upgrade_gas_override: Option<bool>,
}

impl Default for OverrideArgs {
    fn default() -> Self {
        // Construct default values using the clap parser.
        // This works since none of the cli flags are required.
        Self::parse_from::<[_; 0], &str>([])
    }
}

impl OverrideArgs {
    /// Applies the override args to the given rollup config.
    pub fn apply(&self, config: RollupConfig) -> RollupConfig {
        let hardforks = kona_genesis::HardForkConfig {
            regolith_time: config.hardforks.regolith_time,
            canyon_time: self.canyon_override.or(config.hardforks.canyon_time),
            delta_time: self.delta_override.or(config.hardforks.delta_time),
            ecotone_time: self.ecotone_override.or(config.hardforks.ecotone_time),
            fjord_time: self.fjord_override.or(config.hardforks.fjord_time),
            granite_time: self.granite_override.or(config.hardforks.granite_time),
            holocene_time: self.holocene_override.or(config.hardforks.holocene_time),
            pectra_blob_schedule_time: self
                .pectra_blob_schedule_override
                .or(config.hardforks.pectra_blob_schedule_time),
            isthmus_time: self.isthmus_override.or(config.hardforks.isthmus_time),
            jovian_time: self.jovian_override.or(config.hardforks.jovian_time),
            karst_time: self.karst_override.or(config.hardforks.karst_time),
            keep_karst_upgrade_gas: self
                .keep_karst_upgrade_gas_override
                .unwrap_or(config.hardforks.keep_karst_upgrade_gas),
            lagoon_time: self.lagoon_override.or(config.hardforks.lagoon_time),
        };
        RollupConfig { hardforks, ..config }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A mock command that uses the override args.
    #[derive(Parser, Debug, Clone)]
    #[command(about = "Mock command")]
    struct MockCommand {
        /// Override flags.
        #[clap(flatten)]
        pub override_flags: OverrideArgs,
    }

    #[test]
    fn test_apply_overrides() {
        let args = MockCommand::parse_from([
            "test",
            "--canyon-override",
            "1699981200",
            "--delta-override",
            "1703203200",
            "--ecotone-override",
            "1708534800",
            "--fjord-override",
            "1716998400",
            "--granite-override",
            "1723478400",
            "--holocene-override",
            "1732633200",
            "--pectra-blob-schedule-override",
            "1745000000",
            "--isthmus-override",
            "1740000000",
            "--jovian-override",
            "1745000001",
            "--karst-override",
            "1750000000",
            "--lagoon-override",
            "1755000000",
            "--keep-karst-upgrade-gas-override=true",
        ]);
        let config = RollupConfig::default();
        let updated_config = args.override_flags.apply(config);
        assert_eq!(
            updated_config.hardforks,
            kona_genesis::HardForkConfig {
                regolith_time: Default::default(),
                canyon_time: Some(1699981200),
                delta_time: Some(1703203200),
                ecotone_time: Some(1708534800),
                fjord_time: Some(1716998400),
                granite_time: Some(1723478400),
                holocene_time: Some(1732633200),
                pectra_blob_schedule_time: Some(1745000000),
                isthmus_time: Some(1740000000),
                jovian_time: Some(1745000001),
                karst_time: Some(1750000000),
                keep_karst_upgrade_gas: true,
                lagoon_time: Some(1755000000),
            }
        );
    }

    #[test]
    fn test_apply_default_overrides() {
        // Use OP Mainnet rollup config.
        let config = kona_registry::ROLLUP_CONFIGS
            .get(&10)
            .expect("No config found for chain ID 10")
            .clone();
        let init_forks = config.hardforks;
        let args = MockCommand::parse_from(["test"]);
        let updated_config = args.override_flags.apply(config);
        assert_eq!(updated_config.hardforks, init_forks);
    }

    #[test]
    fn test_default_override_flags() {
        let args = MockCommand::parse_from(["test"]);
        assert_eq!(
            args.override_flags,
            OverrideArgs {
                canyon_override: None,
                delta_override: None,
                ecotone_override: None,
                fjord_override: None,
                granite_override: None,
                holocene_override: None,
                pectra_blob_schedule_override: None,
                isthmus_override: None,
                jovian_override: None,
                karst_override: None,
                lagoon_override: None,
                keep_karst_upgrade_gas_override: None,
            }
        );
        // Sanity check that the default impl matches the expected default values.
        assert_eq!(args.override_flags, OverrideArgs::default());
    }
}
