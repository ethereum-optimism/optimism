# Execution Layer Development

This document provides guidance for AI agents working with the OP Stack execution layer:
EVM execution, state transitions, block processing, and the L2-specific modifications the OP
Stack carries on top of upstream Ethereum execution.

## Execution-Layer Clients

- **op-reth** is the primary execution-layer implementation. It lives in the monorepo at
  `rust/op-reth`, built on [reth](https://github.com/paradigmxyz/reth) with OP Stack
  extensions (deposit transactions, L1 fee model, OP hardforks). It executes on op-evm2.
- **kona-client** carries its own execution path for fault proofs (and future zk proofs).
  It does **not** embed op-reth: the proof program executes blocks via `op-revm` and
  `op-alloy` directly through `kona-executor` (`rust/kona/crates/proof/executor`), keeping the
  proof binary minimal. See [fault-proofs.md](fault-proofs.md).
- **op-geth** is a **deprecated** execution-layer client (`ethereum-optimism/op-geth`, a fork
  of go-ethereum) that the monorepo does not depend on. The Go code uses upstream
  go-ethereum, with the OP Stack types, fees and chain config in `op-core/*`; read
  [upstream-go-ethereum.md](upstream-go-ethereum.md) when Go code touches those or reads L2 blocks
  and receipts.

## EVM crates

- **op-revm** (`rust/op-revm`) executes a single transaction on revm: deposits, the L1 and
  operator fees, the OP precompile set and the fork-to-L1-spec mapping.
- **alloy-op-evm** (`rust/alloy-op-evm`) executes a block on op-revm: system calls, the DA
  footprint, post-exec refunds and receipts. kona-executor builds on these two.
- **op-evm2** (`rust/op-evm2`) implements both levels on the
  [evm2](https://github.com/alloy-rs/evm2) engine: transaction handlers in `src/handler/`,
  precompiles in `src/precompiles.rs`, fees in `src/l1block.rs` and the block executor in
  `src/block/`. Its tests check it against op-revm and alloy-op-evm.
- **reth-optimism-evm** (`rust/op-reth/crates/evm`) adapts op-evm2 to reth: `OpEvmConfig`
  implements reth's `ConfigureEvm`, and its `OpBlockExecutor` forwards reth's `BlockExecutor`
  to op-evm2's. Every transaction it hands to op-evm2 carries its EIP-2718 encoding, from which
  the L1 data fee, the operator fee and the DA footprint are computed; only simulated calls
  (`eth_call`, `eth_estimateGas`) run without one and so pay neither fee. A storage error is
  fatal for evm2 (reth's `ProviderError` keeps `Database::is_fatal`'s default), so it fails the
  block as an internal error and never marks a transaction or block invalid.

An execution rule lives in both op-evm2 and the op-revm / alloy-op-evm pair, so a change to one
side needs the same change on the other. The required `rust-op-evm2-parity` check fails a PR that
changes `rust/op-revm/src/` or `rust/alloy-op-evm/src/` without changing `rust/op-evm2/`. For a
change with no op-evm2 counterpart, add the trailer `Op-Evm2-Parity: n/a (<reason>)` to a commit
of the PR. Run it locally with `just check-op-evm2-parity` from `rust/`.

`rust/Cargo.toml` pins evm2 by a full `rev`. The required `rust-reth-tag-pin` job also runs
`just check-evm2-pin`, which fails unless every evm2 git dependency and `[patch]` entry pins that
one `rev` from a repository GitHub resolves to `alloy-rs/evm2`, every tracked `Cargo.lock`
resolves evm2 to it, and the commit is on the upstream default branch. GitHub serves fork-only
commits through the upstream URL, so a repository allow-list alone does not catch them. Locally
it uses `GITHUB_TOKEN` or `GH_TOKEN` when set.

## Scope

The execution layer: EVM execution, state transitions, block processing, and the L2-specific
modifications the OP Stack adds on top of upstream Ethereum execution.

## Key Concepts

- **Deposit transactions**: system-level transactions (type `0x7E`) originating from L1
  deposits.
- **L1 fee computation**: an additional fee component charged on each L2 transaction based on
  its L1 data cost.
- **Sequencer fee vault**: collection of L2 execution fees.
- **EIP implementation**: carrying upstream EIPs with L2 adaptations.

## Invariants

- **Deposit success**: deposit transactions always succeed at the execution level — they
  do not revert on gas. Deposit transaction handling must not break the standard EVM
  execution path.
- **L1 fee accuracy**: the L1 fee calculation must match the on-chain L1 oracle exactly.
- **Determinism**: the state transition function is deterministic. The same inputs must
  produce identical results across op-reth and kona-client's execution path.
- **Gas limit enforcement**: block gas limit enforcement must account for deposit
  transactions.

## Key Differences from Upstream Execution

- Deposit transaction type (`0x7E`) handling.
- Fee model modifications: L1 data fee and operator fee.
- Sequencer-specific block building.
- OP hardfork schedule (Canyon, Ecotone, Fjord, Granite, Holocene, Isthmus, …).

## Testing Requirements

- The upstream execution test suite must continue passing.
- Deposit transaction tests covering all edge cases.
- L1 fee calculation tests against known reference values.
- State transition consistency between op-reth and kona-client's execution path.
