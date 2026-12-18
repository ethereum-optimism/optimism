#!/usr/bin/env bash
# Runs a command as a build from the public mirrors: `ops/scripts/public-build.sh <command...>`,
# or `just public <recipe> [args]` from the repo root or rust/.
#
# The Rust manifests pin reth from the private canonical ethereum-optimism/reth-private. Its
# public mirror ethereum-optimism/reth has the same commits and tags, so a git `insteadOf`
# rewrite fetches them from the mirror and Cargo.lock stays unchanged. The rewrite is appended
# to any GIT_CONFIG_* entries already set, and Cargo's built-in git ignores those, hence
# CARGO_NET_GIT_FETCH_WITH_CLI. Only URLs that start with the reth-private URL are rewritten.
# Go needs no redirect: every Go module is public.
#
# PUBLIC_BUILD=1 reaches Docker builds as a build arg (docker-bake.hcl and the `docker build`
# recipes pass it), where the Rust Dockerfiles apply the same rewrite.
set -euo pipefail

n="${GIT_CONFIG_COUNT:-0}"
export "GIT_CONFIG_KEY_${n}=url.https://github.com/ethereum-optimism/reth.insteadOf"
export "GIT_CONFIG_VALUE_${n}=https://github.com/ethereum-optimism/reth-private"
export GIT_CONFIG_COUNT=$((n + 1))
export CARGO_NET_GIT_FETCH_WITH_CLI=true
export PUBLIC_BUILD=1

exec "$@"
