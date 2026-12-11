# Reth fork carried patches

The patches the current `ethereum-optimism/reth` branch carries beyond its upstream base. The
step 2 audit of [UPDATING-RETH](UPDATING-RETH.md) decides on each update which of them the
new base already contains; this file says what the audit should expect and how to carry the
patches that need more than a cherry-pick. Update it in the monorepo PR that pins a fork
change: add a row for each new pick, and drop a row once the pinned base contains its fix.

| Patch | Upstream | First release | Fork PRs |
| --- | --- | --- | --- |
| [No peer penalty for empty header and body responses](#no-peer-penalty-for-empty-header-and-body-responses) | paradigmxyz/reth#28442 | none yet (2026-12-08) | ethereum-optimism/reth#58 (`op-v2.8.1`), ethereum-optimism/reth#59 (`op-v2.11.0`) |
| | paradigmxyz/reth#28858 | none yet (2026-12-08) | ethereum-optimism/reth#58, ethereum-optimism/reth#59 |
| `--txpool.enforce-tracked-nonce` flag | paradigmxyz/reth#28526 | none yet (2026-12-08) | ethereum-optimism/reth#47 (`op-v2.7.0`), ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |
| Skip the empty senders static file when sender recovery is fully pruned | paradigmxyz/reth#28598 | none yet (2026-12-08) | ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |
| url 2.5.9 (RUSTSEC-2026-0592) | paradigmxyz/reth#28654 | none yet (2026-12-08) | ethereum-optimism/reth#53 (`op-v2.7.0`), ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |
| Storage v2 at a nonzero genesis | paradigmxyz/reth#28691 | none yet (2026-12-08) | ethereum-optimism/reth#55 (`op-v2.7.0`), ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |
| curve25519-dalek 5.1.0 | paradigmxyz/reth#28848 | none yet (2026-12-08) | ethereum-optimism/reth#59 |
| Bounded `callMany` request parsing | paradigmxyz/reth#28748 | none yet (2026-12-08) | ethereum-optimism/reth#59 |
| [Masked state trie storage-root test](#masked-state-trie-storage-root-test) | fork-only (`d70cc04`) | never | `op-v2.6.0`, `op-v2.7.0`, ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |
| [Reverts-required overlay shape test](#reverts-required-overlay-shape-test) | fork-only (`e3c4d7b`) | never | ethereum-optimism/reth#56 (`op-v2.8.1`), ethereum-optimism/reth#59 |

Patches without a section are plain `-x` picks from upstream: cherry-pick them onto a new
base that predates their first release.

## No peer penalty for empty header and body responses

Pick paradigmxyz/reth#28442 before paradigmxyz/reth#28858, which rewrites the lines it adds
to the fetcher's `next_best_peer`.

## Masked state trie storage-root test

A fork-only test, not an upstream pick: it pins that `OverlayStateProvider::storage_root` reads
trie nodes through the overlay when partial persistence leaves database storage-trie nodes older
than the persisted hashed storage. The Isthmus withdrawals root depends on it. Its subject has
no PR number, so check its `-x` source (`d70cc04`) by hand in the step 2 audit; carry it onto
every new branch and keep it passing.

## Reverts-required overlay shape test

A fork-only test, added with the paradigmxyz/reth#28249 pick: a prefix-set overlay built below
the persisted tip at masking 0 must carry no anchor-relative storage nodes. Since
paradigmxyz/reth#27651, `OverlayStateProvider::storage_root`, which the Isthmus withdrawals
root goes through, builds that overlay. Keep it on every new branch; it fails without #28249.
