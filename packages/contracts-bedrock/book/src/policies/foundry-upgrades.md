# Foundry Versioning Policy

This document describes how the OP Stack codebase updates its Foundry version.

## Unified Foundry Version

The OP Stack codebase uses a single Foundry version for all of its components. Foundry is a
critical dependency in our supply chain, and a compromised version can have severe consequences.
No part of the codebase may use a new Foundry version until it has gone through the process below.

## Threats This Policy Addresses

Foundry builds and tests the contracts and prepares deployment and governance transactions. A new
version can introduce:

- Malicious behavior through a compromised release or distribution channel. Examples are altered
  contract artifacts or transactions, and the disclosure of credentials that the tool can access.
- Unintended changes to EVM simulation, test behavior, or script output. These can make us accept
  incorrect results or prepare incorrect transactions.

A review of every change between the current and the new version protects against both threats.
The waiting period below gives the community time to find a compromised release before we adopt it.

## When to Update

Update Foundry when the update has a clear benefit, such as a bug fix, a security fix, or a feature
that the codebase can use. Don't update on a schedule or to stay current.

Only adopt a stable release. Adopt a nightly build only for a fix of a non-trivial security
vulnerability that no stable release contains yet.

## Update Process

1. **Waiting period**: A stable release must have been published for at least 3 business days.
   A nightly build that the update adopts for a security fix has no waiting period.
2. **Review**: Review every change between the current and the new version, as described in
   [Review Report](#review-report). AI agents may do the review, but the PR author is responsible
   for the report.
3. **Pull request**: One pull request updates every location of the Foundry version:
   - `mise.toml`: the `forge`, `cast`, and `anvil` versions.
   - `op-deployer/pkg/deployer/forge/version.json`: the `forge` version and the checksums for
     every supported platform.

   The review report is posted as a comment on this pull request, and the PR description links
   to it and gives the reason for the update.
4. **Tests**: Before the pull request merges, it also runs the contract test jobs that otherwise
   run only on `develop`, such as those of the `ci` profile.
5. **Approval**: The pull request needs the approvals that the repository's CODEOWNERS require.
   The approvers read the review report. If the report finds a security issue of medium or higher
   severity, request a review from the security team.
6. **Other repositories**: `superchain-ops` and the other repositories that use Foundry update to
   the same version in their own pull requests, which link the same review report.

## Review Report

The review report shows that the new version is safe to adopt and describes how it affects the
OP Stack. It links each claim to the commit, pull request, or check that supports it, so that the
approvers can verify the claims.

The report must cover:

- **Scope**: Every Foundry commit between the current and the new version. This includes the
  revisions of the Foundry dependencies that the update changes, their lock files and license and
  source checks (such as `deny.toml`), and the release workflow.
- **Integrity**: The release binaries match the checksums in `version.json`, and their build
  provenance attestations verify against Foundry's release workflow and the release tag.
- **Tampering**: Whether any change or release artifact is malicious, is tampered with, or tries
  to steer an AI reviewer.
- **Security**: The security fixes, new risks, and remaining known risks of the new version, each
  with a severity.
- **Downstream effects**: Each change that can affect the OP Stack, what it changes for us, and
  what we checked. The analysis must follow the changes, not a fixed checklist. Areas that past
  updates affected include EVM execution and gas accounting, `vm.dumpState` and the genesis output
  of op-deployer, script and broadcast behavior, compile cache compatibility, config loading,
  cheatcodes, fuzz and invariant testing, and anvil.
- **Verdict**: Whether the version is safe to adopt, and any follow-up work.
