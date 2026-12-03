#!/usr/bin/env python3
"""Report OP code that mirrors upstream reth/revm/alloy logic and has fallen behind the pin.

Reads `UPSTREAM-MIRROR` tags out of the Rust sources and compares each tag's
last-verified version against what the workspace currently resolves to, so a bump
gets a worklist proportional to what could have drifted rather than a checklist.

Tag grammar, in the doc comment of the mirroring item:

    /// UPSTREAM-MIRROR(<kind>): <crate>@<version> <upstream::symbol::path>

  <kind>     override | copy | delegate | set | port   (see docs/ai/reth-upstream-mirrors.md)
  <crate>    crates.io package name, the name of a package resolved from git (`evm2`), or
             `reth` for the git-pinned family
  <version>  exact semver for crates.io; `rev:<sha7>` for a package resolved from git;
             `rev:<sha7>`, `v<semver>`, `op-<base>-<n>` or `pre-<pr>` for reth
  <symbol>   full upstream path, used to locate the item in upstream sources

Usage:
  upstream-mirrors.py                 list every mirror with its status
  upstream-mirrors.py --stale-only    only the stale bump worklist
  upstream-mirrors.py --json          machine-readable, for CI comments
  upstream-mirrors.py --check         exit 1 on tag or workspace metadata errors
  upstream-mirrors.py --check-tag-pin exit 1 unless reth is pinned by tag, lockfiles included
  upstream-mirrors.py --check-evm2-pin exit 1 unless evm2 is pinned to a commit on upstream's
                                      default branch, lockfiles included
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import time
import tomllib
import urllib.request
from dataclasses import asdict, dataclass
from enum import StrEnum
from pathlib import Path
from urllib.parse import parse_qs, quote, urlsplit

RUST_ROOT = Path(__file__).resolve().parent.parent

RUST_PATH = r"[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*"
TAG_HEAD = (
    r"UPSTREAM-MIRROR\((?P<kind>[a-z]+)\):\s*"
    r"(?P<crate>[A-Za-z0-9_-]+)@(?P<version>[A-Za-z0-9_.:+-]+)\s+"
)
TAG_RE = re.compile(
    rf"^{TAG_HEAD}(?:`(?P<quoted_symbol>{RUST_PATH})`|(?P<bare_symbol>{RUST_PATH}))$"
)
TAG_PROSE_RE = re.compile(rf"^{TAG_HEAD}`{RUST_PATH}`\s*\S")
DOC_RE = re.compile(r"^\s*(///|//!)\s?(.*)$")
KINDS = {"override", "copy", "delegate", "set", "port"}

REQUIREMENT_RE = re.compile(r"\s*[\^=]?\s*(?P<version>[0-9]+(?:\.[0-9]+){0,2})\s*")

SEMVER_RE = re.compile(
    r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
    r"(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?"
    r"(?:\+([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$"
)


class ConfigError(RuntimeError):
    """Invalid or ambiguous workspace dependency metadata."""

class Status(StrEnum):
    MALFORMED = "malformed"
    UNKNOWN_CRATE = "unknown-crate"
    AMBIGUOUS_VERSION = "ambiguous-version"
    AHEAD = "ahead"
    STALE = "stale"
    FROZEN = "frozen"
    CURRENT = "current"


@dataclass(frozen=True)
class SemVer:
    major: int
    minor: int
    patch: int
    prerelease: tuple[tuple[int, int | str], ...] | None = None
    build: str | None = None

    def __lt__(self, other: SemVer) -> bool:
        return self.precedence_key() < other.precedence_key()

    def precedence_key(self) -> tuple[object, ...]:
        return (
            self.major,
            self.minor,
            self.patch,
            self.prerelease is None,
            self.prerelease or (),
        )


def parse_semver(value: str) -> SemVer:
    """Parse one complete SemVer 2.0 token."""
    match = SEMVER_RE.fullmatch(value)
    if match is None:
        raise ValueError(f"invalid semver {value!r}")

    prerelease = None
    if match.group(4) is not None:
        identifiers: list[tuple[int, int | str]] = []
        for identifier in match.group(4).split("."):
            if identifier.isdigit():
                if len(identifier) > 1 and identifier.startswith("0"):
                    raise ValueError(f"invalid semver {value!r}")
                identifiers.append((0, int(identifier)))
            else:
                identifiers.append((1, identifier))
        prerelease = tuple(identifiers)

    return SemVer(
        major=int(match.group(1)),
        minor=int(match.group(2)),
        patch=int(match.group(3)),
        prerelease=prerelease,
        build=match.group(5),
    )


@dataclass(frozen=True)
class ForkTag:
    """A reth fork tag `op-<base>-<n>`: the `n`th pinned commit of the fork branch built on
    upstream `<base>`, a release (`v<semver>`) or a commit (short sha)."""

    base: SemVer | str
    n: int


def parse_fork_tag(value: str) -> ForkTag:
    # The counter is the last `-<n>`: a release base may carry a prerelease (`v2.7.0-rc.1`).
    match = re.fullmatch(r"op-(?P<base>.+)-(?P<n>0|[1-9][0-9]*)", value)
    if match is None:
        raise ValueError(f"invalid reth fork tag {value!r}")
    base = match.group("base")
    if base.startswith("v"):
        return ForkTag(parse_semver(base[1:]), int(match.group("n")))
    if re.fullmatch(r"[0-9a-f]{7,40}", base):
        return ForkTag(base, int(match.group("n")))
    raise ValueError(f"invalid reth fork tag base {base!r}")


def fork_tag_order(verified: ForkTag, pinned: ForkTag) -> int | None:
    """Sign of `verified - pinned`, or `None` when commit bases leave them unordered."""
    if verified.base == pinned.base:
        return (verified.n > pinned.n) - (verified.n < pinned.n)
    if isinstance(verified.base, SemVer) and isinstance(pinned.base, SemVer):
        a, b = verified.base.precedence_key(), pinned.base.precedence_key()
        return (a > b) - (a < b)
    return None


def parse_reth_token(value: str) -> tuple[str, SemVer | ForkTag | str]:
    """Validate and classify a reth-family pin token."""
    if re.fullmatch(r"rev:[0-9a-f]{7}", value):
        return "rev", value[4:]
    if re.fullmatch(r"pre-[1-9][0-9]*", value):
        return "pre", value[4:]
    if value.startswith("v"):
        return "tag", parse_semver(value[1:])
    if value.startswith("op-"):
        return "fork", parse_fork_tag(value)
    raise ValueError(f"invalid reth pin token {value!r}")


@dataclass
class Mirror:
    kind: str
    crate: str
    verified: str
    symbol: str
    file: str
    line: int
    pinned: str = ""
    repo: str = ""
    status: Status | None = None
    note: str = ""


def normalized_repo(url: str) -> str:
    match = re.fullmatch(r"https://github\.com/([\w.-]+/reth)(?:\.git)?/?", url)
    if match is None:
        raise ConfigError(f"unsupported reth git source {url!r}")
    return match.group(1)


def find_tags(root: Path = RUST_ROOT) -> list[Mirror]:
    files = subprocess.run(
        ["git", "ls-files", "-z", "*.rs"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    ).stdout.split("\0")
    out: list[Mirror] = []
    for rel in filter(None, files):
        path = root / rel
        text = path.read_text(encoding="utf8", errors="replace")
        if "UPSTREAM-MIRROR" not in text:
            continue
        lines = text.splitlines()
        in_fence = False
        for n, line in enumerate(lines, 1):
            # Only doc comments carry tags: a plain `//` note, a string literal or a
            # `#[doc = "..."]` attribute naming the token is prose about tags, not one.
            doc = DOC_RE.match(line)
            if doc is None:
                in_fence = False
                continue
            # A doc comment that shows the tag format inside a code fence documents the
            # grammar; it does not declare a mirror. The fence ends with its comment block.
            if doc.group(2).lstrip().startswith("```"):
                in_fence = not in_fence
                continue
            if in_fence or "UPSTREAM-MIRROR" not in line:
                continue
            # rustfmt may wrap a tag across doc-comment lines. Stop as soon as
            # the complete tag matches, before maintenance prose begins.
            parts, i, match = [], n - 1, None
            while i < len(lines) and (doc := DOC_RE.match(lines[i])) and doc.group(2).strip():
                parts.append(doc.group(2).strip())
                if match := TAG_RE.fullmatch(" ".join(parts)):
                    break
                i += 1
            if match:
                out.append(Mirror(
                    kind=match.group("kind"),
                    crate=match.group("crate"),
                    verified=match.group("version"),
                    symbol=match.group("quoted_symbol") or match.group("bare_symbol"),
                    file=rel,
                    line=n,
                ))
            else:
                # rustfmt reflows the prose onto the tag line when the blank `///` line
                # that separates them is missing, which reads as a tag with a long symbol.
                note = (
                    "prose follows the symbol; separate a tag from its prose with a blank doc line"
                    if TAG_PROSE_RE.match(" ".join(parts))
                    else "does not match the tag grammar"
                )
                out.append(Mirror(kind="?", crate="?", verified="?", symbol="?",
                                  file=rel, line=n, status=Status.MALFORMED, note=note))
    return out


def locked_versions(lock_path: Path | None = None) -> dict[str, set[str]]:
    """Every package version the main workspace resolves to, grouped by package name."""
    path = lock_path or RUST_ROOT / "Cargo.lock"
    with path.open("rb") as lock_file:
        packages = tomllib.load(lock_file).get("package", [])

    versions: dict[str, set[str]] = {}
    crates_io = "registry+https://github.com/rust-lang/crates.io-index"
    for package in packages:
        if package.get("source") == crates_io:
            versions.setdefault(package["name"], set()).add(package["version"])
    return versions


def is_reth_source(source: str) -> bool:
    """Whether a lockfile `git+` source is a reth repository, whatever its host or scheme."""
    path = urlsplit(source.split("#", 1)[0].removeprefix("git+")).path.removesuffix("/")
    return path.removesuffix(".git").endswith("/reth")


def locked_git_revisions(lock_path: Path | None = None) -> dict[str, set[str]]:
    """Every commit the main workspace resolves a git package to, grouped by package name.

    The reth family is left out: its tags name the family's one pin, not a member package.
    """
    path = lock_path or RUST_ROOT / "Cargo.lock"
    with path.open("rb") as lock_file:
        packages = tomllib.load(lock_file).get("package", [])

    revisions: dict[str, set[str]] = {}
    for package in packages:
        source = package.get("source", "")
        if not source.startswith("git+") or is_reth_source(source):
            continue
        commit = source.rpartition("#")[2]
        if re.fullmatch(r"[0-9a-f]{40}", commit) is None:
            raise ConfigError(f"git source of {package['name']} has no locked commit: {source!r}")
        revisions.setdefault(package["name"], set()).add(commit)
    return revisions


def reth_pin(manifest_path: Path | None = None) -> tuple[str, str]:
    """Return the one consistent (pin token, source repo) used by the reth family."""
    path = manifest_path or RUST_ROOT / "Cargo.toml"
    with path.open("rb") as manifest_file:
        manifest = tomllib.load(manifest_file)

    dependencies = manifest.get("workspace", {}).get("dependencies", {})
    sources: set[tuple[str, str, str]] = set()
    for dependency in dependencies.values():
        if not isinstance(dependency, dict) or "git" not in dependency:
            continue
        git = dependency["git"]
        if not re.search(r"/reth(?:\.git)?/?$", git):
            continue

        refs = [key for key in ("tag", "rev") if key in dependency]
        if len(refs) != 1:
            raise ConfigError(f"reth dependency must declare exactly one tag or rev: {dependency}")
        ref = refs[0]
        value = dependency[ref]
        try:
            if ref == "tag":
                kind, _ = parse_reth_token(value)
                if kind not in ("tag", "fork"):
                    raise ValueError("manifest tag must be v<semver> or op-<base>-<n>")
            elif re.fullmatch(r"[0-9a-f]{7,40}", value) is None:
                raise ValueError(f"invalid reth revision {value!r}")
        except ValueError as error:
            raise ConfigError(f"invalid reth {ref} {value!r}: {error}") from error
        sources.add((ref, value, normalized_repo(git)))

    if len(sources) != 1:
        raise ConfigError(
            f"expected one consistent reth repository and pin, found {sorted(sources)!r}"
        )
    ref, value, repo = sources.pop()
    token = value if ref == "tag" else f"rev:{value[:7]}"
    return token, repo


def tracked_lockfiles(root: Path | None = None) -> list[Path]:
    """Every `Cargo.lock` git tracks under `root` (default: the Rust workspace)."""
    root = root or RUST_ROOT
    files = subprocess.run(
        ["git", "ls-files", "-z", "*Cargo.lock"],
        cwd=root, stdout=subprocess.PIPE, text=True, check=True,
    ).stdout.split("\0")
    locks = [root / rel for rel in filter(None, files)]
    if not locks:
        raise ConfigError(f"no tracked Cargo.lock under {root}")
    return locks


def locked_reth_sources(lock_path: Path) -> dict[str, int]:
    """Crate count per reth git source in a lockfile, keyed by the source without its commit."""
    with lock_path.open("rb") as lock_file:
        packages = tomllib.load(lock_file).get("package", [])

    sources: dict[str, int] = {}
    for package in packages:
        source = package.get("source", "")
        if source.startswith("git+") and is_reth_source(source):
            source = source.split("#", 1)[0]
            sources[source] = sources.get(source, 0) + 1
    return sources


def locked_source_matches(source: str, token: str, repo: str) -> bool:
    """Whether a locked reth source resolves through exactly the workspace's tag and repository."""
    url = urlsplit(source.removeprefix("git+"))
    try:
        locked_repo = normalized_repo(f"{url.scheme}://{url.netloc}{url.path}")
    except ConfigError:
        return False
    return locked_repo == repo and parse_qs(url.query) == {"tag": [token]}


def fork_tag_branch(tag: str) -> str:
    """The `op-<base>` branch an `op-<base>-<n>` fork tag belongs to."""
    parse_fork_tag(tag)
    return tag.rsplit("-", 1)[0]


def github_api(path: str, attempts: int = 3) -> dict:
    """GET `https://api.github.com/<path>` and return its JSON object.

    Authenticates with `GITHUB_TOKEN`, `GH_TOKEN` or `MISE_GITHUB_TOKEN` when set, follows
    repository redirects, retries transient failures, and raises `ConfigError` once the attempts
    are used up. An HTTP error, a 404 or a rate limit included, counts as a failure.
    """
    url = f"https://api.github.com/{path}"
    headers = {"Accept": "application/vnd.github+json", "User-Agent": "upstream-mirrors"}
    token = next(
        (os.environ[name] for name in ("GITHUB_TOKEN", "GH_TOKEN", "MISE_GITHUB_TOKEN")
         if os.environ.get(name)),
        None,
    )
    if token:
        headers["Authorization"] = f"Bearer {token}"
    error: Exception | None = None
    for attempt in range(attempts):
        try:
            with urllib.request.urlopen(urllib.request.Request(url, headers=headers), timeout=30) as response:
                body = json.load(response)
            if not isinstance(body, dict):
                raise ValueError(f"unexpected response {body!r}")
            return body
        except (OSError, ValueError) as caught:
            error = caught
            if attempt + 1 < attempts:
                time.sleep(2 ** attempt)
    raise ConfigError(f"GitHub API {path}: {error}")


def compare_status(repo: str, base: str, head: str) -> str:
    """GitHub's compare status of `head` against `base` (`ahead`, `identical`, `behind`, ...)."""
    path = f"repos/{repo}/compare/{quote(base, safe='')}...{quote(head, safe='')}"
    try:
        return github_api(path)["status"]
    except (ConfigError, KeyError) as error:
        raise ConfigError(f"cannot compare {base}...{head} on {repo}: {error}") from error


def github_repository(repo: str) -> tuple[str, str]:
    """The canonical `owner/name` and default branch of `repo`, after GitHub's redirects."""
    try:
        body = github_api(f"repos/{repo}")
        return body["full_name"], body["default_branch"]
    except (ConfigError, KeyError) as error:
        raise ConfigError(f"cannot look up repository {repo}: {error}") from error


def tag_pin(manifest_path: Path | None = None, lockfiles: list[Path] | None = None) -> str:
    """Return the reth family's tag; raise `ConfigError` unless every check below holds.

    The workspace pins a tag, not a `rev`. Every reth source in every lockfile resolves through
    that tag and repository, which also catches a member manifest pinning reth outside the
    workspace pin, and at least one does. A fork tag's commit is on its `op-<base>` branch.
    """
    token, repo = reth_pin(manifest_path)
    if token.startswith("rev:"):
        raise ConfigError(
            f"reth is pinned by rev {token[4:]} on {repo}: pin a v<semver> release tag or an "
            "op-<base>-<n> fork tag before the PR leaves draft "
            "(rust/UPDATING-RETH.md, \"Pinning a fork change\")"
        )
    locked = {
        lock: locked_reth_sources(lock)
        for lock in (tracked_lockfiles() if lockfiles is None else lockfiles)
    }
    if not any(locked.values()):
        raise ConfigError(f"no reth git source in any tracked lockfile: {sorted(map(str, locked))}")
    errors = [
        f"{lock}: {source} ({count} crate{'' if count == 1 else 's'})"
        for lock, sources in locked.items()
        for source, count in sorted(sources.items())
        if not locked_source_matches(source, token, repo)
    ]
    if errors:
        raise ConfigError(
            f"lockfiles resolve reth from sources other than the workspace pin "
            f"github.com/{repo} tag {token}:\n  " + "\n  ".join(errors)
        )
    if parse_reth_token(token)[0] == "fork":
        branch = fork_tag_branch(token)
        status = compare_status(repo, token, branch)
        if status not in ("ahead", "identical"):
            raise ConfigError(
                f"fork tag {token} is not on branch {branch} of {repo} (compare status "
                f"{status!r}): tag a commit that is on the branch once fork CI passed on it "
                "(rust/UPDATING-RETH.md, \"The reth fork\")"
            )
    return token


EVM2_UPSTREAM = "alloy-rs/evm2"


def github_repo(url: str) -> str:
    """The `owner/name` of a `https://github.com/owner/name` git URL."""
    match = re.fullmatch(r"https://github\.com/([\w.-]+/[\w.-]+?)(?:\.git)?/?", url)
    if match is None:
        raise ConfigError(f"unsupported git source {url!r}: only https://github.com repositories")
    return match.group(1)


def is_evm2_git(name: str, dependency: object) -> bool:
    """Whether a manifest dependency entry is a git dependency on the evm2 repository family."""
    if not isinstance(dependency, dict):
        return name.startswith("evm2")
    package = dependency.get("package", name)
    git = dependency.get("git", "")
    repo_name = urlsplit(git).path.rstrip("/").removesuffix(".git").rsplit("/", 1)[-1]
    return package.startswith("evm2") or name.startswith("evm2") or repo_name.lower() == "evm2"


def evm2_manifest_pins(manifest_path: Path | None = None) -> dict[str, tuple[str, str]]:
    """Every evm2 git dependency of the workspace and its `[patch]` tables, as `(repo, rev)`.

    Each entry must be a git dependency on a github.com repository pinned by a full 40-hex
    `rev`, so a pin names one commit and cannot move with a branch or tag.
    """
    path = manifest_path or RUST_ROOT / "Cargo.toml"
    with path.open("rb") as manifest_file:
        manifest = tomllib.load(manifest_file)

    entries = [
        (f"workspace.dependencies.{name}", name, dependency)
        for name, dependency in manifest.get("workspace", {}).get("dependencies", {}).items()
    ]
    entries += [
        (f"patch.{source!r}.{name}", name, dependency)
        for source, table in manifest.get("patch", {}).items()
        for name, dependency in table.items()
    ]
    pins: dict[str, tuple[str, str]] = {}
    for where, name, dependency in entries:
        if not is_evm2_git(name, dependency):
            continue
        if not isinstance(dependency, dict) or "git" not in dependency:
            raise ConfigError(f"{where}: evm2 must be a git dependency pinned by rev")
        refs = sorted(key for key in ("rev", "tag", "branch") if key in dependency)
        if refs != ["rev"]:
            raise ConfigError(f"{where}: evm2 must be pinned by `rev` alone, found {refs}")
        rev = dependency["rev"]
        if re.fullmatch(r"[0-9a-f]{40}", rev) is None:
            raise ConfigError(f"{where}: evm2 rev {rev!r} is not a full 40-hex commit")
        pins[where] = (github_repo(dependency["git"]), rev)
    return pins


def locked_evm2_sources(lock_path: Path) -> dict[str, str]:
    """The locked commit of every evm2 git package in a lockfile, keyed by `name source`."""
    with lock_path.open("rb") as lock_file:
        packages = tomllib.load(lock_file).get("package", [])
    locked: dict[str, str] = {}
    for package in packages:
        source = package.get("source", "")
        if not source.startswith("git+"):
            continue
        url, _, commit = source.removeprefix("git+").partition("#")
        url = url.split("?", 1)[0]
        if is_evm2_git(package["name"], {"git": url}):
            locked[f"{package['name']} {source}"] = commit
    return locked


def evm2_pin(manifest_path: Path | None = None, lockfiles: list[Path] | None = None) -> str:
    """Return the evm2 commit; raise `ConfigError` unless every check below holds.

    Every evm2 git dependency and `[patch]` entry pins the same full `rev`. Each repository it
    names resolves, through GitHub's redirects, to the upstream repository, so a fork does not
    pass by its URL. Every locked evm2 package resolves to that commit, which also catches a
    member manifest pinning evm2 on its own, and at least one does. The commit is on the
    upstream default branch: GitHub serves fork-only commits through the upstream URL, and only
    the compare status tells them apart.
    """
    pins = evm2_manifest_pins(manifest_path)
    if not pins:
        raise ConfigError("no evm2 git dependency in the workspace manifest")
    revs = {rev for _, rev in pins.values()}
    if len(revs) != 1:
        raise ConfigError(
            "evm2 dependencies pin different revs:\n  "
            + "\n  ".join(f"{where}: {rev}" for where, (_, rev) in sorted(pins.items()))
        )
    rev = revs.pop()

    locked = {
        lock: locked_evm2_sources(lock)
        for lock in (tracked_lockfiles() if lockfiles is None else lockfiles)
    }
    if not any(locked.values()):
        raise ConfigError(f"no evm2 git source in any tracked lockfile: {sorted(map(str, locked))}")
    errors = [
        f"{lock}: {package}"
        for lock, packages in locked.items()
        for package, commit in sorted(packages.items())
        if commit != rev
    ]
    if errors:
        raise ConfigError(
            f"lockfiles resolve evm2 to commits other than the pinned rev {rev}:\n  "
            + "\n  ".join(errors)
        )

    default_branch = ""
    for repo in sorted({repo for repo, _ in pins.values()}):
        canonical, default_branch = github_repository(repo)
        if canonical.lower() != EVM2_UPSTREAM:
            raise ConfigError(
                f"evm2 git source github.com/{repo} is {canonical}, not {EVM2_UPSTREAM}: pin "
                f"evm2 from {EVM2_UPSTREAM} or a repository GitHub redirects to it"
            )
    status = compare_status(EVM2_UPSTREAM, rev, default_branch)
    if status not in ("ahead", "identical"):
        raise ConfigError(
            f"evm2 rev {rev} is not on {default_branch} of {EVM2_UPSTREAM} (compare status "
            f"{status!r}): pin a commit that upstream has merged"
        )
    return rev


def workspace_requirements(manifest_path: Path | None = None) -> dict[str, str]:
    """The version requirement each crates.io dependency is declared with in the workspace."""
    path = manifest_path or RUST_ROOT / "Cargo.toml"
    with path.open("rb") as manifest_file:
        manifest = tomllib.load(manifest_file)

    requirements: dict[str, str] = {}
    for name, dependency in manifest.get("workspace", {}).get("dependencies", {}).items():
        if isinstance(dependency, str):
            requirements[name] = dependency
        elif isinstance(dependency, dict) and not dependency.keys() & {"git", "path"}:
            version = dependency.get("version")
            if isinstance(version, str):
                requirements[name] = version
    return requirements


def compat_class(version: SemVer) -> tuple[int, ...]:
    """The range cargo keeps a version inside: crates differing here never unify."""
    if version.major:
        return (version.major,)
    if version.minor:
        return (0, version.minor)
    return (0, 0, version.patch)


def requirement_compat_class(requirement: str) -> tuple[int, ...] | None:
    """The compatibility range a manifest requirement selects, or `None` if it spans more
    than one. `2`, `^2.3.0` and `0.38` each pick one; `0`, `*` and `>=1, <3` do not."""
    match = REQUIREMENT_RE.fullmatch(requirement)
    if match is None:
        return None
    parts = [int(part) for part in match.group("version").split(".")]
    if parts[0]:
        return (parts[0],)
    if len(parts) > 1 and parts[1]:
        return (0, parts[1])
    if len(parts) > 2:
        return (0, 0, parts[2])
    return None


def narrow_to_workspace_range(versions: set[str], requirement: str | None) -> set[str]:
    """The locked versions the workspace's own requirement accepts, or all of them when the
    requirement is absent, unselective, or matches none."""
    wanted = requirement_compat_class(requirement) if requirement else None
    if wanted is None:
        return versions
    selected = set()
    for version in versions:
        try:
            if compat_class(parse_semver(version)) == wanted:
                selected.add(version)
        except ValueError:
            continue
    return selected or versions


def freeze_port(mirror: Mirror) -> None:
    """A `port` is deliberately behind the pin, so report its staleness as frozen. An
    overshot version stays an error: it cannot have been verified against the pin."""
    if mirror.kind == "port" and mirror.status == Status.STALE:
        mirror.status, mirror.note = Status.FROZEN, ""


def classify(
    mirrors: list[Mirror],
    *,
    locked: dict[str, set[str]] | None = None,
    reth_info: tuple[str, str] | None = None,
    requirements: dict[str, str] | None = None,
    git_revisions: dict[str, set[str]] | None = None,
) -> list[Mirror]:
    locked = locked if locked is not None else locked_versions()
    git_revisions = git_revisions if git_revisions is not None else locked_git_revisions()
    requirements = requirements if requirements is not None else workspace_requirements()
    reth, reth_repo = reth_info if reth_info is not None else reth_pin()
    for mirror in mirrors:
        if mirror.status == Status.MALFORMED:
            continue
        if mirror.kind not in KINDS:
            mirror.status, mirror.note = Status.MALFORMED, f"unknown kind {mirror.kind!r}"
            continue

        if mirror.crate == "reth":
            mirror.pinned, mirror.repo = reth, reth_repo
            try:
                verified_kind, verified = parse_reth_token(mirror.verified)
                pinned_kind, pinned = parse_reth_token(reth)
            except ValueError as error:
                mirror.status, mirror.note = Status.MALFORMED, str(error)
                continue

            if mirror.verified == reth:
                mirror.status = Status.CURRENT
            elif verified_kind == pinned_kind == "tag":
                if verified < pinned:
                    mirror.status = Status.STALE
                elif pinned < verified:
                    mirror.status = Status.AHEAD
                    mirror.note = "verified version is newer than the pin"
                else:
                    mirror.status = Status.STALE
                    mirror.note = "version differs only by build metadata"
            elif (
                verified_kind == pinned_kind == "fork"
                and (order := fork_tag_order(verified, pinned)) is not None
                and order > 0
            ):
                mirror.status = Status.AHEAD
                mirror.note = "verified version is newer than the pin"
            else:
                # Git revisions, deleted pre-PR sources and tokens of different kinds have
                # no total ordering. A differing valid token is review work, never silently
                # current; an older fork tag lands here too.
                mirror.status = Status.STALE
            freeze_port(mirror)
            continue

        if (revisions := git_revisions.get(mirror.crate)) is not None:
            if re.fullmatch(r"rev:[0-9a-f]{7}", mirror.verified) is None:
                mirror.status = Status.MALFORMED
                mirror.note = "a package resolved from git takes `rev:<sha7>`"
                continue
            mirror.pinned = ",".join(sorted(f"rev:{commit[:7]}" for commit in revisions))
            if len(revisions) != 1:
                mirror.status = Status.AMBIGUOUS_VERSION
                mirror.note = "multiple resolved commits; the tag does not identify which one it mirrors"
            elif mirror.verified == mirror.pinned:
                mirror.status = Status.CURRENT
            else:
                # Commits have no ordering: a differing one is review work.
                mirror.status = Status.STALE
            freeze_port(mirror)
            continue

        try:
            verified = parse_semver(mirror.verified)
        except ValueError as error:
            # A `reth-*` name with a pin token means the git source, which the tag records
            # as one family; the `reth-*` crates on crates.io take their resolved semver.
            git_pinned = mirror.crate.startswith("reth-") and mirror.verified.startswith(
                ("rev:", "v", "pre-")
            )
            mirror.status = Status.MALFORMED
            mirror.note = (
                "use `reth` for the git-pinned family, not a member crate name"
                if git_pinned
                else str(error)
            )
            continue

        versions = locked.get(mirror.crate)
        if versions is None:
            mirror.status = Status.UNKNOWN_CRATE
            mirror.note = "not in rust/Cargo.lock — renamed, dropped, or a typo in the tag"
            continue
        if len(versions) != 1:
            # Several incompatible releases of one crate can coexist in the lock when an
            # unrelated dependency pulls an older line. A tag mirrors what our own crates
            # build against, so narrow to the range the workspace's requirement selects.
            versions = narrow_to_workspace_range(versions, requirements.get(mirror.crate))
        if len(versions) != 1:
            mirror.status = Status.AMBIGUOUS_VERSION
            mirror.pinned = ",".join(sorted(versions))
            mirror.note = "multiple resolved versions; the tag does not identify which one it mirrors"
            continue

        mirror.pinned = next(iter(versions))
        try:
            pinned = parse_semver(mirror.pinned)
        except ValueError as error:
            raise ConfigError(f"invalid Cargo.lock version for {mirror.crate}: {error}") from error

        if mirror.verified == mirror.pinned:
            mirror.status = Status.CURRENT
        elif verified < pinned:
            mirror.status = Status.STALE
        elif pinned < verified:
            mirror.status = Status.AHEAD
            mirror.note = "verified version is newer than the pin"
        else:
            mirror.status = Status.STALE
            mirror.note = "version differs only by build metadata"
        freeze_port(mirror)
    return mirrors


ORDER = {
    Status.MALFORMED: 0,
    Status.UNKNOWN_CRATE: 1,
    Status.AMBIGUOUS_VERSION: 2,
    Status.AHEAD: 3,
    Status.STALE: 4,
    Status.FROZEN: 5,
    Status.CURRENT: 6,
}


def select_mirrors(mirrors: list[Mirror], *, stale_only: bool) -> list[Mirror]:
    return [mirror for mirror in mirrors if mirror.status == Status.STALE] if stale_only else mirrors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--stale-only", action="store_true")
    parser.add_argument("--json", action="store_true")
    parser.add_argument(
        "--check",
        action="store_true",
        help="exit 1 on malformed/ahead/unknown/ambiguous tags (not on stale)",
    )
    parser.add_argument(
        "--check-tag-pin",
        action="store_true",
        help="exit 1 unless the reth family is pinned by a release or fork tag",
    )
    parser.add_argument(
        "--check-evm2-pin",
        action="store_true",
        help="exit 1 unless evm2 is pinned to a commit on the upstream default branch",
    )
    args = parser.parse_args(argv)

    if args.check_evm2_pin:
        try:
            print(f"evm2 pinned to {evm2_pin()}, on the default branch of {EVM2_UPSTREAM}")
        except (
            ConfigError, OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError
        ) as error:
            print(f"error: {error}", file=sys.stderr)
            return 1
        return 0

    if args.check_tag_pin:
        try:
            print(f"reth pinned by tag {tag_pin()}")
        except (
            ConfigError, OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError
        ) as error:
            print(f"error: {error}", file=sys.stderr)
            return 1
        return 0

    try:
        mirrors = classify(find_tags())
    except (ConfigError, OSError, subprocess.CalledProcessError, tomllib.TOMLDecodeError) as error:
        print(f"error: cannot inspect upstream mirrors: {error}", file=sys.stderr)
        return 1

    for mirror in mirrors:
        if not isinstance(mirror.status, Status):
            unknown = mirror.status
            mirror.status = Status.MALFORMED
            mirror.note = f"internal unknown status {unknown!r}"

    mirrors.sort(key=lambda mirror: (
        ORDER[mirror.status],
        mirror.crate,
        mirror.file,
        mirror.line,
    ))
    successful = {Status.CURRENT, Status.STALE, Status.FROZEN}
    bad = [mirror for mirror in mirrors if mirror.status not in successful]
    shown = select_mirrors(mirrors, stale_only=args.stale_only)
    if args.check and args.stale_only:
        shown = [
            mirror
            for mirror in mirrors
            if mirror.status == Status.STALE or mirror.status not in successful
        ]

    if args.json:
        print(json.dumps([asdict(mirror) for mirror in shown], indent=2))
    else:
        for mirror in shown:
            src = f" [{mirror.repo}]" if mirror.repo else ""
            print(
                f"{mirror.status:<18} {mirror.kind:<9} {mirror.crate}@{mirror.verified}{src}"
                f"{'' if mirror.status in (Status.CURRENT, Status.MALFORMED) else f' (pin {mirror.pinned})'}"
            )
            print(f"{'':<18} {mirror.symbol}")
            print(
                f"{'':<18} {mirror.file}:{mirror.line}"
                + (f"  -- {mirror.note}" if mirror.note else "")
            )
        counts: dict[Status, int] = {}
        for mirror in mirrors:
            counts[mirror.status] = counts.get(mirror.status, 0) + 1
        print(
            f"\n{len(mirrors)} mirrors: "
            + ", ".join(f"{count} {status}" for status, count in sorted(counts.items()))
        )

    if args.check:
        if not mirrors:
            # Renaming the token or moving the crates out of `rust/` would otherwise leave
            # the check permanently, silently green.
            print("error: no UPSTREAM-MIRROR tags found in the tree", file=sys.stderr)
            return 1
        if bad:
            print(f"\nerror: {len(bad)} tag(s) need fixing (see above)", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
