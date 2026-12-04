//! Contains the [`OpSpecId`] type and its implementation.
use evm2::SpecId;

/// Optimism spec id.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
#[allow(non_camel_case_types)]
pub enum OpSpecId {
    /// Bedrock spec id.
    BEDROCK = 100,
    /// Regolith spec id.
    REGOLITH,
    /// Canyon spec id.
    CANYON,
    /// Ecotone spec id.
    ECOTONE,
    /// Fjord spec id.
    FJORD,
    /// Granite spec id.
    GRANITE,
    /// Holocene spec id.
    HOLOCENE,
    /// Isthmus spec id.
    ISTHMUS,
    /// Jovian spec id.
    JOVIAN,
    /// Karst spec id.
    KARST,
    /// Lagoon spec id.
    LAGOON,
}

impl OpSpecId {
    /// Converts the [`OpSpecId`] into the Ethereum [`SpecId`] whose semantics it activates.
    ///
    /// UPSTREAM-MIRROR(set): evm2@rev:66687c1 `evm2::SpecId`
    ///
    /// A new upstream `SpecId` needs a decision here: which OP fork (if any) turns it on.
    pub const fn into_eth_spec(self) -> SpecId {
        match self {
            Self::BEDROCK | Self::REGOLITH => SpecId::MERGE,
            Self::CANYON => SpecId::SHANGHAI,
            Self::ECOTONE | Self::FJORD | Self::GRANITE | Self::HOLOCENE => SpecId::CANCUN,
            Self::ISTHMUS | Self::JOVIAN => SpecId::PRAGUE,
            // Lagoon (the hardfork that activates interop) is newer than Karst, so its eth base
            // must not be older than Karst's (OSAKA).
            Self::KARST | Self::LAGOON => SpecId::OSAKA,
        }
    }

    /// Checks if the [`OpSpecId`] is enabled in the other [`OpSpecId`].
    pub const fn is_enabled_in(self, other: Self) -> bool {
        other as u8 <= self as u8
    }

    /// The position of the [`OpSpecId`] in [`OpSpecId::ALL`].
    pub(crate) const fn index(self) -> usize {
        self as usize - Self::BEDROCK as usize
    }
}

/// Defines [`OpSpecId::ALL`] as the listed specs. It does not compile unless they are every
/// [`OpSpecId`], oldest first.
macro_rules! all_specs {
    ($($spec:ident),+ $(,)?) => {
        impl OpSpecId {
            /// Every [`OpSpecId`], oldest first.
            pub const ALL: [Self; [$(Self::$spec),+].len()] = [$(Self::$spec),+];
        }

        const _: () = {
            const fn lists(spec: OpSpecId) {
                match spec {
                    $(OpSpecId::$spec)|+ => {}
                }
            }
            let mut index = 0;
            while index < OpSpecId::ALL.len() {
                lists(OpSpecId::ALL[index]);
                assert!(OpSpecId::ALL[index].index() == index);
                index += 1;
            }
        };
    };
}

all_specs![
    BEDROCK, REGOLITH, CANYON, ECOTONE, FJORD, GRANITE, HOLOCENE, ISTHMUS, JOVIAN, KARST, LAGOON,
];

impl From<OpSpecId> for SpecId {
    fn from(spec: OpSpecId) -> Self {
        spec.into_eth_spec()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use alloc::{string::ToString, vec};
    use alloy_op_hardforks::OpHardfork;

    /// Defines `FORK_CHRONOLOGY` as the listed pairs of a fork and its spec. It does not
    /// compile unless the forks are [`OpHardfork::VARIANTS`] and the specs [`OpSpecId::ALL`],
    /// both oldest first.
    macro_rules! fork_chronology {
        ($(($fork:ident, $spec:ident)),+ $(,)?) => {
            /// The OP forks with their specs, oldest first.
            pub(crate) const FORK_CHRONOLOGY: [(OpHardfork, OpSpecId); OpSpecId::ALL.len()] =
                [$((OpHardfork::$fork, OpSpecId::$spec)),+];

            const _: () = {
                assert!(FORK_CHRONOLOGY.len() == OpHardfork::VARIANTS.len());
                let mut index = 0;
                while index < FORK_CHRONOLOGY.len() {
                    let (fork, spec) = FORK_CHRONOLOGY[index];
                    assert!(fork.idx() == OpHardfork::VARIANTS[index].idx());
                    assert!(spec as u8 == OpSpecId::ALL[index] as u8);
                    index += 1;
                }
            };
        };
    }

    fork_chronology![
        (Bedrock, BEDROCK),
        (Regolith, REGOLITH),
        (Canyon, CANYON),
        (Ecotone, ECOTONE),
        (Fjord, FJORD),
        (Granite, GRANITE),
        (Holocene, HOLOCENE),
        (Isthmus, ISTHMUS),
        (Jovian, JOVIAN),
        (Karst, KARST),
        (Lagoon, LAGOON),
    ];

    /// The Ethereum spec of each OP spec is the L1 fork that the OP fork implies.
    #[test]
    fn eth_spec_is_the_implied_l1_fork() {
        for (fork, spec) in FORK_CHRONOLOGY {
            let l1_fork = fork.implied_l1_fork().to_string();
            let implied = match l1_fork.as_str() {
                "Paris" => SpecId::MERGE,
                "Shanghai" => SpecId::SHANGHAI,
                "Cancun" => SpecId::CANCUN,
                "Prague" => SpecId::PRAGUE,
                "Osaka" => SpecId::OSAKA,
                _ => panic!("not an L1 fork that an OP fork implies: {l1_fork}"),
            };

            assert_eq!(spec.into_eth_spec(), implied, "{fork:?}");
        }
    }

    #[test]
    fn test_op_spec_id_eth_spec_compatibility() {
        // Define test cases: (OpSpecId, enabled in ETH specs, enabled in OP specs)
        let test_cases = [
            (
                OpSpecId::BEDROCK,
                vec![
                    (SpecId::MERGE, true),
                    (SpecId::SHANGHAI, false),
                    (SpecId::CANCUN, false),
                    (SpecId::OSAKA, false),
                ],
                vec![(OpSpecId::BEDROCK, true), (OpSpecId::REGOLITH, false)],
            ),
            (
                OpSpecId::REGOLITH,
                vec![
                    (SpecId::MERGE, true),
                    (SpecId::SHANGHAI, false),
                    (SpecId::CANCUN, false),
                    (SpecId::OSAKA, false),
                ],
                vec![(OpSpecId::BEDROCK, true), (OpSpecId::REGOLITH, true)],
            ),
            (
                OpSpecId::CANYON,
                vec![
                    (SpecId::MERGE, true),
                    (SpecId::SHANGHAI, true),
                    (SpecId::CANCUN, false),
                    (SpecId::OSAKA, false),
                ],
                vec![
                    (OpSpecId::BEDROCK, true),
                    (OpSpecId::REGOLITH, true),
                    (OpSpecId::CANYON, true),
                ],
            ),
            (
                OpSpecId::ECOTONE,
                vec![
                    (SpecId::MERGE, true),
                    (SpecId::SHANGHAI, true),
                    (SpecId::CANCUN, true),
                    (SpecId::OSAKA, false),
                ],
                vec![
                    (OpSpecId::BEDROCK, true),
                    (OpSpecId::REGOLITH, true),
                    (OpSpecId::CANYON, true),
                    (OpSpecId::ECOTONE, true),
                ],
            ),
            (
                OpSpecId::FJORD,
                vec![
                    (SpecId::MERGE, true),
                    (SpecId::SHANGHAI, true),
                    (SpecId::CANCUN, true),
                    (SpecId::OSAKA, false),
                ],
                vec![
                    (OpSpecId::BEDROCK, true),
                    (OpSpecId::REGOLITH, true),
                    (OpSpecId::CANYON, true),
                    (OpSpecId::ECOTONE, true),
                    (OpSpecId::FJORD, true),
                ],
            ),
            (
                OpSpecId::JOVIAN,
                vec![
                    (SpecId::PRAGUE, true),
                    (SpecId::SHANGHAI, true),
                    (SpecId::CANCUN, true),
                    (SpecId::MERGE, true),
                ],
                vec![
                    (OpSpecId::BEDROCK, true),
                    (OpSpecId::REGOLITH, true),
                    (OpSpecId::CANYON, true),
                    (OpSpecId::ECOTONE, true),
                    (OpSpecId::FJORD, true),
                    (OpSpecId::HOLOCENE, true),
                    (OpSpecId::ISTHMUS, true),
                    (OpSpecId::JOVIAN, true),
                ],
            ),
            (
                OpSpecId::KARST,
                vec![
                    (SpecId::OSAKA, true),
                    (SpecId::PRAGUE, true),
                    (SpecId::SHANGHAI, true),
                    (SpecId::CANCUN, true),
                    (SpecId::MERGE, true),
                ],
                vec![
                    (OpSpecId::BEDROCK, true),
                    (OpSpecId::REGOLITH, true),
                    (OpSpecId::CANYON, true),
                    (OpSpecId::ECOTONE, true),
                    (OpSpecId::FJORD, true),
                    (OpSpecId::HOLOCENE, true),
                    (OpSpecId::ISTHMUS, true),
                    (OpSpecId::JOVIAN, true),
                    (OpSpecId::KARST, true),
                ],
            ),
        ];

        for (op_spec, eth_tests, op_tests) in test_cases {
            // Test ETH spec compatibility
            for (eth_spec, expected) in eth_tests {
                assert_eq!(
                    op_spec.into_eth_spec().enables(eth_spec),
                    expected,
                    "{:?} should {} be enabled in ETH {:?}",
                    op_spec,
                    if expected { "" } else { "not " },
                    eth_spec
                );
            }

            // Test OP spec compatibility
            for (other_op_spec, expected) in op_tests {
                assert_eq!(
                    op_spec.is_enabled_in(other_op_spec),
                    expected,
                    "{:?} should {} be enabled in OP {:?}",
                    op_spec,
                    if expected { "" } else { "not " },
                    other_op_spec
                );
            }
        }
    }

    #[test]
    fn karst_and_lagoon_eth_base_is_osaka() {
        // Lagoon (the hardfork that activates interop) is newer than Karst, so it must not
        // downgrade the eth base below Karst's OSAKA.
        assert_eq!(OpSpecId::KARST.into_eth_spec(), SpecId::OSAKA);
        assert_eq!(OpSpecId::LAGOON.into_eth_spec(), SpecId::OSAKA);
    }

    /// Conformance guard: the eth base spec must be non-decreasing across the OP fork chronology
    /// (oldest to newest). A newer OP fork must never map to an older eth base.
    #[test]
    fn eth_base_is_monotonic_across_chronology() {
        for pair in OpSpecId::ALL.windows(2) {
            let [older, newer] = [pair[0], pair[1]];
            // The chronology must agree with the discriminant ordering.
            assert!(newer.is_enabled_in(older), "{newer:?} should be newer than {older:?}");
            assert!(
                newer.into_eth_spec() >= older.into_eth_spec(),
                "{newer:?} eth base {:?} is older than {older:?} eth base {:?}",
                newer.into_eth_spec(),
                older.into_eth_spec(),
            );
        }
    }
}
