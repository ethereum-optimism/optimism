#!/usr/bin/env python3
"""Fail a branch that changes op-revm or alloy-op-evm sources but not op-evm2.

op-evm2 implements the execution rules of op-revm (transaction level) and alloy-op-evm (block
level) on the evm2 engine, so a consensus change has to land in both. The check passes when the
change touches no file under `rust/op-revm/src/` or `rust/alloy-op-evm/src/`, when it also
touches a file under `rust/op-evm2/`, or when one of the PR's commits carries the trailer

    Op-Evm2-Parity: n/a (<reason>)

with a non-empty reason, for a change that has no op-evm2 counterpart.

The check cannot tell whether an op-evm2 change mirrors the other change: any change under
`rust/op-evm2/` satisfies it.

On a branch, the change is the commits of `--head` that `--base` does not have, compared from
their merge base. A merge-queue build (`--branch gh-readonly-queue/<base>/pr-<n>-<sha>`) tests
the commits of one queue entry on top of `<sha>`, so the change is `<sha>..--head`. The queue
squashes the PR and drops its trailers, so the trailers come from the head of PR <n>, fetched
from `origin`.

Usage:
  check-op-evm2-parity.py [--base origin/develop] [--head HEAD] [--branch <ci-branch>]

Exits 1 on a parity failure, and 2 when the PR head cannot be fetched or a merge-queue branch
name has an unexpected form.
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import time

TRAILER = "Op-Evm2-Parity"
REASON_RE = re.compile(r"^n/a \((?P<reason>.*\S.*)\)$")
QUEUE_BRANCH_RE = re.compile(r"^gh-readonly-queue/.+/pr-(?P<pr>[0-9]+)-(?P<base>[0-9a-f]{40})$")
FETCH_RETRY_DELAYS = (2, 4)

MIRRORED = ("rust/op-revm/src/", "rust/alloy-op-evm/src/")
MIRROR = "rust/op-evm2/"


class FetchError(Exception):
    pass


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], check=True, capture_output=True, text=True
    ).stdout


def fetch_pr_head(pr: str) -> str:
    """Fetches the head of PR `pr` from `origin`, retrying transient failures."""
    ref = f"refs/pull/{pr}/head"
    for delay in (*FETCH_RETRY_DELAYS, None):
        try:
            git("fetch", "--quiet", "origin", ref)
            return git("rev-parse", "FETCH_HEAD").strip()
        except subprocess.CalledProcessError as error:
            if delay is None:
                raise FetchError(f"git fetch origin {ref}: {error.stderr.strip()}") from error
            time.sleep(delay)
    raise AssertionError("unreachable")


def changed_files(base: str, head: str) -> list[str]:
    return git("diff", "--name-only", "--no-renames", f"{base}..{head}").splitlines()


def trailer_values(base: str, head: str) -> list[str]:
    """Every `Op-Evm2-Parity` trailer value in the commits of `base..head`."""
    out = git(
        "log",
        f"--format=%(trailers:key={TRAILER},valueonly,separator=%x1f)%x1e",
        f"{base}..{head}",
    )
    return [v.strip() for entry in out.split("\x1e") for v in entry.split("\x1f") if v.strip()]


def check(changed: list[str], trailers: list[str]) -> list[str]:
    """Returns the error lines for a change, or nothing if it passes."""
    mirrored = [f for f in changed if f.startswith(MIRRORED)]
    if not mirrored or any(f.startswith(MIRROR) for f in changed):
        return []
    if any(REASON_RE.match(v) for v in trailers):
        return []

    errors = [
        "This change touches op-revm or alloy-op-evm sources but nothing in rust/op-evm2:",
        *(f"  {f}" for f in mirrored),
        "",
        "op-evm2 implements the same execution rules on evm2. Either:",
        "  - make the same change in rust/op-evm2, or",
        f"  - if the change has no op-evm2 counterpart, add the trailer `{TRAILER}: n/a (<reason>)`",
        "    to a commit of the PR, for example:",
        f"      git commit --allow-empty -m 'op-evm2: no counterpart' --trailer '{TRAILER}: n/a (<reason>)'",
    ]
    if trailers:
        errors += ["", "Trailers found without the form `n/a (<reason>)`:"]
        errors += [f"  {TRAILER}: {v}" for v in trailers]
    return errors


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--base", default="origin/develop", help="the target branch")
    parser.add_argument("--head", default="HEAD", help="the branch head")
    parser.add_argument(
        "--branch", default="", help="the CI branch name, to find the PR of a merge-queue build"
    )
    args = parser.parse_args()

    queue = QUEUE_BRANCH_RE.match(args.branch)
    if queue is None and args.branch.startswith("gh-readonly-queue/"):
        print(f"Unexpected merge-queue branch name: {args.branch}", file=sys.stderr)
        return 2
    if queue is None:
        changes_from = git("merge-base", args.base, args.head).strip()
        changed = changed_files(changes_from, args.head)
        trailers = trailer_values(changes_from, args.head)
    else:
        changes_from = queue["base"]
        changed = changed_files(changes_from, args.head)
        try:
            pr_head = fetch_pr_head(queue["pr"])
        except FetchError as error:
            print(
                f"Could not fetch the head of PR #{queue['pr']} to read its trailers: {error}\n"
                "This is a fetch failure, not an op-evm2 parity failure. Rerun the job.",
                file=sys.stderr,
            )
            return 2
        pr_base = git("merge-base", args.base, pr_head).strip()
        trailers = trailer_values(pr_base, pr_head)

    errors = check(changed, trailers)
    if errors:
        print("\n".join(errors), file=sys.stderr)
        return 1
    print(f"op-evm2 parity: ok ({changes_from[:12]}..{args.head})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
