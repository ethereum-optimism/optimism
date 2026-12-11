//! Contains the OP Stack precompiles of each fork.
//!
//! The OP Stack limits the input size of the precompiles whose cost in a fault proof grows with
//! their input. A call with a larger input fails like any other failed precompile call.
use crate::{AsOpTx, OpEvmTypes, OpSpecId, OpTx};
use alloc::{borrow::Cow, boxed::Box};
use core::fmt;
use evm2::{
    Precompiles, SpecId,
    precompiles::{
        BLS12_381_G1_ADD, BLS12_381_G2_ADD, BLS12_381_MAP_FP_TO_G1, BLS12_381_MAP_FP2_TO_G2,
        MODEXP_OSAKA, P256VERIFY, P256VERIFY_OSAKA, PrecompileMap,
    },
};
use once_cell::race::OnceBox;

/// Returns the precompiles of `spec` for an EVM with transactions of type [`OpTx`].
pub fn op_precompiles(spec: OpSpecId) -> Precompiles<OpEvmTypes> {
    static CACHE: OpPrecompileCache<OpTx> = OpPrecompileCache::new();
    CACHE.get(spec)
}

/// The precompiles of every spec for an EVM with transactions of type `X`, each built on first
/// use.
///
/// Keep one in a `static`, so that every EVM of a spec shares its precompiles:
///
/// ```
/// use op_evm2::{OpPrecompileCache, OpSpecId, OpTx};
///
/// static PRECOMPILES: OpPrecompileCache<OpTx> = OpPrecompileCache::new();
///
/// let precompiles = PRECOMPILES.get(OpSpecId::ISTHMUS);
/// ```
pub struct OpPrecompileCache<X: AsOpTx> {
    maps: [OnceBox<PrecompileMap<OpEvmTypes<X>>>; OpSpecId::ALL.len()],
}

impl<X: AsOpTx> OpPrecompileCache<X> {
    /// Creates a cache that holds no precompiles yet.
    pub const fn new() -> Self {
        Self { maps: [const { OnceBox::new() }; OpSpecId::ALL.len()] }
    }

    /// Returns the precompiles of `spec`.
    pub fn get(&'static self, spec: OpSpecId) -> Precompiles<OpEvmTypes<X>> {
        let map = &self.maps[spec.index()];
        Precompiles::new(Cow::Borrowed(map.get_or_init(|| Box::new(op_precompile_map(spec)))))
    }
}

impl<X: AsOpTx> Default for OpPrecompileCache<X> {
    fn default() -> Self {
        Self::new()
    }
}

impl<X: AsOpTx> fmt::Debug for OpPrecompileCache<X> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpPrecompileCache").finish_non_exhaustive()
    }
}

/// Builds the precompiles of `spec` by address, for an EVM with transactions of type `X`.
///
/// [`OpPrecompileCache`] keeps one map per spec.
///
/// UPSTREAM-MIRROR(set): evm2@rev:66687c1 `evm2::Precompiles::base`
///
/// Up to Ecotone the set is the upstream set of the mapped Ethereum spec. From Fjord it is the
/// upstream Cancun set plus the precompiles listed here: a precompile that upstream adds to a
/// later Ethereum spec is not inherited. Re-check the upstream sets up to Cancun, and the
/// upstream descriptors used here.
pub fn op_precompile_map<X: AsOpTx>(spec: OpSpecId) -> PrecompileMap<OpEvmTypes<X>> {
    let has = |fork| spec.is_enabled_in(fork);
    if !has(OpSpecId::FJORD) {
        return Precompiles::base(spec.into_eth_spec()).as_map().clone();
    }

    let mut map = Precompiles::base(SpecId::CANCUN).as_map().clone();
    map.insert(if has(OpSpecId::KARST) { P256VERIFY_OSAKA() } else { P256VERIFY() });
    if has(OpSpecId::GRANITE) {
        map.insert(bn254_pair::precompile(spec));
    }
    if has(OpSpecId::ISTHMUS) {
        map.extend([
            BLS12_381_G1_ADD(),
            BLS12_381_G2_ADD(),
            BLS12_381_MAP_FP_TO_G1(),
            BLS12_381_MAP_FP2_TO_G2(),
        ]);
        map.extend(bls12_381::precompiles(spec));
    }
    if has(OpSpecId::KARST) {
        map.insert(MODEXP_OSAKA());
    }
    map.shrink_to_fit();
    map
}

/// Defines the runner of a precompile with an input size limit, and its descriptor.
macro_rules! limited_precompile {
    (
        $(#[$doc:meta])*
        $run:ident / $precompile:ident = ($address:expr, $id:expr), $max:ident, $halt:expr =>
        $inner:path
    ) => {
        $(#[$doc])*
        pub fn $run(input: &[u8], gas: &mut GasTracker) -> PrecompileResult {
            if input.len() > $max {
                return Err($halt.into());
            }
            $inner(input, gas)
        }

        define_precompiles! {
            const $precompile = ($address, $id) => $run;
        }
    };
}

/// The BN254 pairing precompile with the OP Stack input size limits.
pub mod bn254_pair {
    use crate::OpSpecId;
    use alloy_primitives::{Address, address};
    use evm2::{
        EvmTypesHost,
        interpreter::GasTracker,
        precompiles::{
            Precompile, PrecompileHalt, PrecompileId, PrecompileResult, bn254::pair::run_istanbul,
            define_precompiles,
        },
    };

    const ADDRESS: Address = address!("0x0000000000000000000000000000000000000008");

    /// The largest input of the pairing precompile from Granite.
    pub const GRANITE_MAX_INPUT_SIZE: usize = 112_687;
    /// The largest input of the pairing precompile from Jovian.
    pub const JOVIAN_MAX_INPUT_SIZE: usize = 81_984;
    /// The largest input of the pairing precompile from Karst.
    pub const KARST_MAX_INPUT_SIZE: usize = 57_600;

    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Granite.
        run_pair_granite / GRANITE = (ADDRESS, PrecompileId::Bn254Pairing),
        GRANITE_MAX_INPUT_SIZE, PrecompileHalt::Bn254PairLength => run_istanbul
    }
    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Jovian.
        run_pair_jovian / JOVIAN = (ADDRESS, PrecompileId::Bn254Pairing),
        JOVIAN_MAX_INPUT_SIZE, PrecompileHalt::Bn254PairLength => run_istanbul
    }
    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Karst.
        run_pair_karst / KARST = (ADDRESS, PrecompileId::Bn254Pairing),
        KARST_MAX_INPUT_SIZE, PrecompileHalt::Bn254PairLength => run_istanbul
    }

    /// Returns the pairing precompile of `spec`, which must have Granite enabled.
    pub(super) const fn precompile<T: EvmTypesHost>(spec: OpSpecId) -> Precompile<T> {
        if spec.is_enabled_in(OpSpecId::KARST) {
            KARST()
        } else if spec.is_enabled_in(OpSpecId::JOVIAN) {
            JOVIAN()
        } else {
            GRANITE()
        }
    }
}

/// The BLS12-381 precompiles with the OP Stack input size limits.
pub mod bls12_381 {
    use crate::OpSpecId;
    use alloc::borrow::Cow;
    use alloy_primitives::{Address, address};
    use evm2::{
        EvmTypesHost,
        interpreter::GasTracker,
        precompiles::{
            Precompile, PrecompileHalt, PrecompileId, PrecompileResult,
            bls12_381::{g1_msm, g2_msm, pairing},
            define_precompiles,
        },
    };

    const G1_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000c");
    const G2_MSM_ADDRESS: Address = address!("0x000000000000000000000000000000000000000e");
    const PAIRING_ADDRESS: Address = address!("0x000000000000000000000000000000000000000f");

    const G1_MSM_TOO_LONG: PrecompileHalt = PrecompileHalt::Other(Cow::Borrowed(
        "G1MSM input length too long for OP Stack input size limitation",
    ));
    const G2_MSM_TOO_LONG: PrecompileHalt = PrecompileHalt::Other(Cow::Borrowed(
        "G2MSM input length too long for OP Stack input size limitation",
    ));
    const PAIRING_TOO_LONG: PrecompileHalt = PrecompileHalt::Other(Cow::Borrowed(
        "Pairing input length too long for OP Stack input size limitation",
    ));

    /// The largest input of the G1 MSM precompile from Isthmus.
    pub const ISTHMUS_G1_MSM_MAX_INPUT_SIZE: usize = 513_760;
    /// The largest input of the G2 MSM precompile from Isthmus.
    pub const ISTHMUS_G2_MSM_MAX_INPUT_SIZE: usize = 488_448;
    /// The largest input of the pairing precompile from Isthmus.
    pub const ISTHMUS_PAIRING_MAX_INPUT_SIZE: usize = 235_008;

    /// The largest input of the G1 MSM precompile from Jovian.
    pub const JOVIAN_G1_MSM_MAX_INPUT_SIZE: usize = 288_960;
    /// The largest input of the G2 MSM precompile from Jovian.
    pub const JOVIAN_G2_MSM_MAX_INPUT_SIZE: usize = 278_784;
    /// The largest input of the pairing precompile from Jovian.
    pub const JOVIAN_PAIRING_MAX_INPUT_SIZE: usize = 156_672;

    /// The largest input of the G1 MSM precompile from Lagoon: 817 points.
    ///
    /// The Lagoon limits keep the transaction that uploads a maximum-size input to the L1
    /// `PreimageOracle` (`loadPrecompilePreimagePart`) under the 128 KiB transaction size limit
    /// of the geth and reth mempools. The Jovian MSM limits exceed the largest calldata that a
    /// Glamsterdam L1 transaction can carry, and the Jovian pairing limit exceeds the mempool
    /// limit.
    pub const LAGOON_G1_MSM_MAX_INPUT_SIZE: usize = 130_720;
    /// The largest input of the G2 MSM precompile from Lagoon: 454 points.
    pub const LAGOON_G2_MSM_MAX_INPUT_SIZE: usize = 130_752;
    /// The largest input of the pairing precompile from Lagoon: 340 pairs.
    pub const LAGOON_PAIRING_MAX_INPUT_SIZE: usize = 130_560;

    limited_precompile! {
        /// Runs the G1 MSM precompile with the input size limit of Isthmus.
        run_g1_msm_isthmus / ISTHMUS_G1_MSM = (G1_MSM_ADDRESS, PrecompileId::Bls12G1Msm),
        ISTHMUS_G1_MSM_MAX_INPUT_SIZE, G1_MSM_TOO_LONG => g1_msm::run
    }
    limited_precompile! {
        /// Runs the G2 MSM precompile with the input size limit of Isthmus.
        run_g2_msm_isthmus / ISTHMUS_G2_MSM = (G2_MSM_ADDRESS, PrecompileId::Bls12G2Msm),
        ISTHMUS_G2_MSM_MAX_INPUT_SIZE, G2_MSM_TOO_LONG => g2_msm::run
    }
    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Isthmus.
        run_pair_isthmus / ISTHMUS_PAIRING = (PAIRING_ADDRESS, PrecompileId::Bls12Pairing),
        ISTHMUS_PAIRING_MAX_INPUT_SIZE, PAIRING_TOO_LONG => pairing::run
    }
    limited_precompile! {
        /// Runs the G1 MSM precompile with the input size limit of Jovian.
        run_g1_msm_jovian / JOVIAN_G1_MSM = (G1_MSM_ADDRESS, PrecompileId::Bls12G1Msm),
        JOVIAN_G1_MSM_MAX_INPUT_SIZE, G1_MSM_TOO_LONG => g1_msm::run
    }
    limited_precompile! {
        /// Runs the G2 MSM precompile with the input size limit of Jovian.
        run_g2_msm_jovian / JOVIAN_G2_MSM = (G2_MSM_ADDRESS, PrecompileId::Bls12G2Msm),
        JOVIAN_G2_MSM_MAX_INPUT_SIZE, G2_MSM_TOO_LONG => g2_msm::run
    }
    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Jovian.
        run_pair_jovian / JOVIAN_PAIRING = (PAIRING_ADDRESS, PrecompileId::Bls12Pairing),
        JOVIAN_PAIRING_MAX_INPUT_SIZE, PAIRING_TOO_LONG => pairing::run
    }
    limited_precompile! {
        /// Runs the G1 MSM precompile with the input size limit of Lagoon.
        run_g1_msm_lagoon / LAGOON_G1_MSM = (G1_MSM_ADDRESS, PrecompileId::Bls12G1Msm),
        LAGOON_G1_MSM_MAX_INPUT_SIZE, G1_MSM_TOO_LONG => g1_msm::run
    }
    limited_precompile! {
        /// Runs the G2 MSM precompile with the input size limit of Lagoon.
        run_g2_msm_lagoon / LAGOON_G2_MSM = (G2_MSM_ADDRESS, PrecompileId::Bls12G2Msm),
        LAGOON_G2_MSM_MAX_INPUT_SIZE, G2_MSM_TOO_LONG => g2_msm::run
    }
    limited_precompile! {
        /// Runs the pairing precompile with the input size limit of Lagoon.
        run_pair_lagoon / LAGOON_PAIRING = (PAIRING_ADDRESS, PrecompileId::Bls12Pairing),
        LAGOON_PAIRING_MAX_INPUT_SIZE, PAIRING_TOO_LONG => pairing::run
    }

    /// Returns the G1 MSM, G2 MSM and pairing precompiles of `spec`, which must have Isthmus
    /// enabled.
    pub(super) const fn precompiles<T: EvmTypesHost>(spec: OpSpecId) -> [Precompile<T>; 3] {
        if spec.is_enabled_in(OpSpecId::LAGOON) {
            [LAGOON_G1_MSM(), LAGOON_G2_MSM(), LAGOON_PAIRING()]
        } else if spec.is_enabled_in(OpSpecId::JOVIAN) {
            [JOVIAN_G1_MSM(), JOVIAN_G2_MSM(), JOVIAN_PAIRING()]
        } else {
            [ISTHMUS_G1_MSM(), ISTHMUS_G2_MSM(), ISTHMUS_PAIRING()]
        }
    }
}
