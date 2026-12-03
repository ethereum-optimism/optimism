#!/usr/bin/env python3
"""Contract tests for the upstream mirror checker."""

from __future__ import annotations

import importlib.util
import io
import json
import re
import shutil
import sys
import subprocess
import tempfile
import textwrap
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from types import SimpleNamespace
from unittest import mock

MODULE_PATH = Path(__file__).with_name("upstream-mirrors.py")
SPEC = importlib.util.spec_from_file_location("upstream_mirrors", MODULE_PATH)
assert SPEC and SPEC.loader
mirrors = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = mirrors
SPEC.loader.exec_module(mirrors)


def tagged_tree(temp: str, sources: dict[str, str]) -> Path:
    """A git repo holding `sources`, staged so `git ls-files` reports them."""
    root = Path(temp)
    subprocess.run(["git", "init", "-q"], cwd=root, check=True)
    for name, text in sources.items():
        (root / name).write_text(text)
    subprocess.run(["git", "add", *sources], cwd=root, check=True)
    return root


class SemVerTests(unittest.TestCase):
    def test_rejects_invalid_semver(self) -> None:
        for value in ("banana", "41.0.0junk", "41.0", "v41.0.0", "1٢.0.0"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                mirrors.parse_semver(value)

    def test_orders_prereleases(self) -> None:
        self.assertLess(mirrors.parse_semver("41.0.0-alpha.1"), mirrors.parse_semver("41.0.0-alpha.2"))
        self.assertLess(mirrors.parse_semver("41.0.0-alpha.2"), mirrors.parse_semver("41.0.0"))

    def test_validates_reth_tokens(self) -> None:
        for value in (
            "rev:aef8d3e",
            "v2.4.0",
            "pre-24284",
            "op-v2.6.0-0",
            "op-v2.7.0-rc.1-12",
            "op-1a2b3c4d5e6f-3",
        ):
            with self.subTest(value=value):
                mirrors.parse_reth_token(value)
        for value in (
            "rev:aef8d",
            "v2.4",
            "pre-main",
            "pre-1٢",
            "garbage",
            "op-v2.6.0",
            "op-v2.6.0-x",
            "op-v2.6-0",
            "op-1a2b3c-0",
            "op-main-0",
        ):
            with self.subTest(value=value), self.assertRaises(ValueError):
                mirrors.parse_reth_token(value)


class WorkspaceParsingTests(unittest.TestCase):
    def test_lockfile_preserves_duplicate_versions(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            lock = Path(temp) / "Cargo.lock"
            lock.write_text(textwrap.dedent("""
                [[package]]
                name = "alloy-consensus"
                version = "1.8.3"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "alloy-consensus"
                version = "2.1.1"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            """))
            self.assertEqual(
                mirrors.locked_versions(lock),
                {"alloy-consensus": {"1.8.3", "2.1.1"}},
            )

    def test_lockfile_ignores_non_cratesio_packages(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            lock = Path(temp) / "Cargo.lock"
            lock.write_text(textwrap.dedent("""
                [[package]]
                name = "example"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "example"
                version = "2.0.0"
                source = "git+https://github.com/example/example#deadbeef"
            """))
            self.assertEqual(mirrors.locked_versions(lock), {"example": {"1.0.0"}})

    def test_lockfile_git_revisions_leave_out_cratesio_and_reth(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            lock = Path(temp) / "Cargo.lock"
            commit = "66687c18b34d3bdbb899f5eb7605070615c03475"
            lock.write_text(textwrap.dedent(f"""
                [[package]]
                name = "example"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"

                [[package]]
                name = "evm2"
                version = "0.1.0"
                source = "git+https://github.com/example/evm2?rev={commit}#{commit}"

                [[package]]
                name = "reth-evm"
                version = "2.4.0"
                source = "git+https://github.com/paradigmxyz/reth?tag=v2.4.0#{commit}"

                [[package]]
                name = "local"
                version = "0.1.0"
            """))
            self.assertEqual(mirrors.locked_git_revisions(lock), {"evm2": {commit}})

    def test_lockfile_git_source_requires_a_locked_commit(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            lock = Path(temp) / "Cargo.lock"
            lock.write_text(textwrap.dedent("""
                [[package]]
                name = "evm2"
                version = "0.1.0"
                source = "git+https://github.com/example/evm2?rev=66687c1"
            """))
            with self.assertRaisesRegex(mirrors.ConfigError, "no locked commit"):
                mirrors.locked_git_revisions(lock)

    def test_reth_pin_requires_one_consistent_source(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "Cargo.toml"
            manifest.write_text(textwrap.dedent("""
                [workspace.dependencies]
                reth-a = { git = "https://github.com/op-rs/reth", rev = "aef8d3ef92117f9" }
                reth-b = { git = "https://github.com/op-rs/reth", rev = "aef8d3ef92117f9" }
            """))
            self.assertEqual(mirrors.reth_pin(manifest), ("rev:aef8d3e", "op-rs/reth"))

            manifest.write_text(textwrap.dedent("""
                [workspace.dependencies]
                reth-a = { git = "https://github.com/op-rs/reth", rev = "aef8d3ef92117f9" }
                reth-b = { git = "https://github.com/op-rs/reth", tag = "v2.5.0" }
            """))
            with self.assertRaises(mirrors.ConfigError):
                mirrors.reth_pin(manifest)

    def test_reth_manifest_tag_accepts_release_and_fork_tags(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "Cargo.toml"
            for value in ("v2.5.0", "op-v2.6.0-0", "op-1a2b3c4d5e6f-2"):
                with self.subTest(value=value):
                    manifest.write_text(textwrap.dedent(f"""
                        [workspace.dependencies]
                        reth = {{ git = "https://github.com/ethereum-optimism/reth", tag = "{value}" }}
                    """))
                    self.assertEqual(
                        mirrors.reth_pin(manifest), (value, "ethereum-optimism/reth")
                    )

    def test_reth_manifest_tag_requires_release_or_fork_tag(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "Cargo.toml"
            for value in ("pre-123", "main", "op-v2.6.0"):
                with self.subTest(value=value):
                    manifest.write_text(textwrap.dedent(f"""
                        [workspace.dependencies]
                        reth = {{ git = "https://github.com/op-rs/reth", tag = "{value}" }}
                    """))
                    with self.assertRaises(mirrors.ConfigError):
                        mirrors.reth_pin(manifest)

    @staticmethod
    def write_pin(root: Path, ref: str, value: str, lock_sources: list[str]) -> None:
        (root / "Cargo.toml").write_text(textwrap.dedent(f"""
            [workspace.dependencies]
            reth = {{ git = "https://github.com/ethereum-optimism/reth", {ref} = "{value}" }}
        """))
        (root / "Cargo.lock").write_text("".join(
            textwrap.dedent(f"""
                [[package]]
                name = "reth-{index}"
                version = "2.7.0"
                source = "{source}#{'0' * 40}"
            """)
            for index, source in enumerate(lock_sources)
        ))

    def test_tag_pin_rejects_rev(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for ref, value in (("tag", "v2.7.0"), ("tag", "op-v2.7.0-0"), ("rev", "0447ceb")):
                with self.subTest(ref=ref, value=value):
                    lock_source = f"git+https://github.com/ethereum-optimism/reth?{ref}={value}"
                    self.write_pin(root, ref, value, [lock_source])
                    lock = [root / "Cargo.lock"]
                    if ref == "tag":
                        with mock.patch.object(mirrors, "compare_status", return_value="ahead"):
                            self.assertEqual(mirrors.tag_pin(root / "Cargo.toml", lock), value)
                    else:
                        with self.assertRaisesRegex(mirrors.ConfigError, "pinned by rev"):
                            mirrors.tag_pin(root / "Cargo.toml", lock)

    def test_tag_pin_requires_every_locked_reth_source_to_match_the_pin(self) -> None:
        pinned = "git+https://github.com/ethereum-optimism/reth?tag=op-v2.7.0-0"
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            for source in (
                "git+https://github.com/ethereum-optimism/reth?rev=0447ceb",
                "git+https://github.com/paradigmxyz/reth?branch=main",
                "git+https://github.com/paradigmxyz/reth",
                "git+https://github.com/ethereum-optimism/reth?tag=main",
                "git+https://github.com/ethereum-optimism/reth?tag=op-v2.6.0-2",
                "git+https://github.com/paradigmxyz/reth?tag=v2.7.0",
                "git+ssh://git@github.com/ethereum-optimism/reth?rev=0447ceb",
                "git+https://gitlab.com/ethereum-optimism/reth.git?tag=op-v2.7.0-0",
            ):
                with self.subTest(source=source):
                    self.write_pin(root, "tag", "op-v2.7.0-0", [pinned, source, source])
                    with self.assertRaisesRegex(
                        mirrors.ConfigError, rf"{re.escape(source)} \(2 crates\)"
                    ):
                        mirrors.tag_pin(root / "Cargo.toml", [root / "Cargo.lock"])

    def test_tag_pin_reports_every_bad_lockfile(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write_pin(
                root, "tag", "op-v2.7.0-0",
                ["git+https://github.com/ethereum-optimism/reth?rev=0447ceb"],
            )
            nested = root / "nested"
            nested.mkdir()
            (nested / "Cargo.lock").write_text((root / "Cargo.lock").read_text())
            with self.assertRaises(mirrors.ConfigError) as raised:
                mirrors.tag_pin(root / "Cargo.toml", [root / "Cargo.lock", nested / "Cargo.lock"])
            self.assertIn(str(root / "Cargo.lock"), str(raised.exception))
            self.assertIn(str(nested / "Cargo.lock"), str(raised.exception))

    def test_tag_pin_requires_a_locked_reth_source(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write_pin(root, "tag", "op-v2.7.0-0", [])
            (root / "Cargo.lock").write_text(textwrap.dedent("""
                [[package]]
                name = "serde"
                version = "1.0.0"
                source = "registry+https://github.com/rust-lang/crates.io-index"
            """))
            with self.assertRaisesRegex(mirrors.ConfigError, "no reth git source"):
                mirrors.tag_pin(root / "Cargo.toml", [root / "Cargo.lock"])

    def test_tag_pin_requires_a_fork_tag_on_its_branch(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write_pin(
                root, "tag", "op-v2.7.0-0",
                ["git+https://github.com/ethereum-optimism/reth?tag=op-v2.7.0-0"],
            )
            args = (root / "Cargo.toml", [root / "Cargo.lock"])
            for status, ok in (
                ("ahead", True), ("identical", True), ("behind", False), ("diverged", False),
            ):
                with self.subTest(status=status):
                    with mock.patch.object(mirrors, "compare_status", return_value=status) as cmp:
                        if ok:
                            self.assertEqual(mirrors.tag_pin(*args), "op-v2.7.0-0")
                        else:
                            with self.assertRaisesRegex(mirrors.ConfigError, "not on branch op-v2.7.0"):
                                mirrors.tag_pin(*args)
                    cmp.assert_called_once_with("ethereum-optimism/reth", "op-v2.7.0-0", "op-v2.7.0")

            with mock.patch.object(
                mirrors, "compare_status", side_effect=mirrors.ConfigError("unreachable")
            ):
                with self.assertRaisesRegex(mirrors.ConfigError, "unreachable"):
                    mirrors.tag_pin(*args)

    def test_tag_pin_skips_the_branch_check_for_release_tags(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write_pin(
                root, "tag", "v2.7.0", ["git+https://github.com/ethereum-optimism/reth?tag=v2.7.0"]
            )
            with mock.patch.object(mirrors, "compare_status") as cmp:
                self.assertEqual(
                    mirrors.tag_pin(root / "Cargo.toml", [root / "Cargo.lock"]), "v2.7.0"
                )
            cmp.assert_not_called()

    def test_fork_tag_branch(self) -> None:
        for tag, branch in (
            ("op-v2.7.0-0", "op-v2.7.0"),
            ("op-v2.8.0-rc.1-3", "op-v2.8.0-rc.1"),
            ("op-1a2b3c4-0", "op-1a2b3c4"),
        ):
            with self.subTest(tag=tag):
                self.assertEqual(mirrors.fork_tag_branch(tag), branch)

    def test_compare_status_retries_then_fails_closed(self) -> None:
        with (
            mock.patch.object(
                mirrors.urllib.request, "urlopen", side_effect=OSError("network down")
            ) as urlopen,
            mock.patch.object(mirrors.time, "sleep"),
        ):
            with self.assertRaisesRegex(mirrors.ConfigError, "network down"):
                mirrors.compare_status("ethereum-optimism/reth", "op-v2.7.0-0", "op-v2.7.0")
        self.assertEqual(urlopen.call_count, 3)

    @unittest.skipUnless(shutil.which("git"), "git is not installed")
    def test_tracked_lockfiles_finds_nested_locks(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "a" / "b").mkdir(parents=True)
            for rel in ("Cargo.lock", "a/b/Cargo.lock", "untracked.lock"):
                (root / rel).write_text("")
            (root / "a" / "Cargo.lock").write_text("")
            subprocess.run(
                ["git", "-C", str(root), "add", "Cargo.lock", "a/b/Cargo.lock"], check=True
            )
            self.assertEqual(
                sorted(mirrors.tracked_lockfiles(root)),
                [root / "Cargo.lock", root / "a/b/Cargo.lock"],
            )

    @unittest.skipUnless(shutil.which("git"), "git is not installed")
    def test_check_tag_pin_cli_reads_the_tracked_lockfiles(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            cases = (
                ("rev", "0447ceb", "git+https://github.com/ethereum-optimism/reth?rev=0447ceb", 1),
                ("tag", "op-v2.7.0-0",
                 "git+https://github.com/ethereum-optimism/reth?rev=0447ceb", 1),
                ("tag", "op-v2.7.0-0",
                 "git+https://github.com/ethereum-optimism/reth?tag=op-v2.7.0-0", 0),
            )
            for ref, value, lock_source, code in cases:
                with self.subTest(ref=ref, lock_source=lock_source):
                    self.write_pin(root, ref, value, [lock_source])
                    subprocess.run(["git", "-C", str(root), "add", "Cargo.lock"], check=True)
                    with (
                        mock.patch.object(mirrors, "RUST_ROOT", root),
                        mock.patch.object(mirrors, "compare_status", return_value="identical"),
                        redirect_stdout(io.StringIO()),
                        redirect_stderr(io.StringIO()),
                    ):
                        self.assertEqual(mirrors.main(["--check-tag-pin"]), code)

    def test_reth_pin_compares_complete_revisions(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "Cargo.toml"
            manifest.write_text(textwrap.dedent("""
                [workspace.dependencies]
                reth-a = { git = "https://github.com/op-rs/reth", rev = "aef8d3e1111111" }
                reth-b = { git = "https://github.com/op-rs/reth", rev = "aef8d3e2222222" }
            """))
            with self.assertRaises(mirrors.ConfigError):
                mirrors.reth_pin(manifest)

    def test_reth_pin_rejects_missing_or_ambiguous_repo(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            manifest = Path(temp) / "Cargo.toml"
            manifest.write_text("[workspace.dependencies]\nfoo = \"1\"\n")
            with self.assertRaises(mirrors.ConfigError):
                mirrors.reth_pin(manifest)

            manifest.write_text(textwrap.dedent("""
                [workspace.dependencies]
                reth-a = { git = "https://github.com/op-rs/reth", rev = "aef8d3ef92117f9" }
                reth-b = { git = "https://github.com/paradigmxyz/reth", rev = "aef8d3ef92117f9" }
            """))
            with self.assertRaises(mirrors.ConfigError):
                mirrors.reth_pin(manifest)

    def test_find_tags_propagates_unreadable_file(self) -> None:
        with tempfile.TemporaryDirectory() as temp, mock.patch.object(
            mirrors.subprocess,
            "run",
            return_value=SimpleNamespace(stdout="missing.rs\0"),
        ):
            with self.assertRaises(OSError):
                mirrors.find_tags(Path(temp))

    def test_find_tags_parses_single_line_and_wrapped_tags(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            (root / "single.rs").write_text(
                "/// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `revm_handler::Handler::refund`\n"
                "fn single() {}\n"
            )
            (root / "wrapped.rs").write_text(
                "// file header\n"
                "/// UPSTREAM-MIRROR(override): revm-handler@41.0.0\n"
                "/// `revm_handler::Handler::catch_error`\n"
                "fn wrapped() {}\n"
            )
            subprocess.run(["git", "add", "single.rs", "wrapped.rs"], cwd=root, check=True)
            (root / "trailing.rs").write_text(
                "/// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 "
                "`revm_handler::Handler::refund`junk\n"
            )
            (root / "unbalanced.rs").write_text(
                "/// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 "
                "`revm_handler::Handler::refund\n"
            )
            subprocess.run(["git", "add", "trailing.rs", "unbalanced.rs"], cwd=root, check=True)

            found = mirrors.find_tags(root)
            self.assertEqual(
                [(entry.file, entry.line, entry.kind, entry.symbol, entry.status) for entry in found],
                [
                    ("single.rs", 1, "copy", "revm_handler::Handler::refund", None),
                    ("trailing.rs", 1, "?", "?", "malformed"),
                    ("unbalanced.rs", 1, "?", "?", "malformed"),
                    ("wrapped.rs", 2, "override", "revm_handler::Handler::catch_error", None),
                ],
            )

    def test_find_tags_ignores_non_doc_mentions(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = tagged_tree(temp, {"other.rs":
                "// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `revm_handler::Handler::refund`\n"
                "const NOTE: &str = \"UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `a::b`\";\n"
                "#[doc = \"UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `a::b`\"]\n"
                "fn other() {}\n"})
            self.assertEqual(mirrors.find_tags(root), [])

    def test_find_tags_ignores_fenced_doc_examples(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = tagged_tree(temp, {"fenced.rs":
                "//! Tag format:\n"
                "//!\n"
                "//! ```text\n"
                "//! UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `revm_handler::Handler::refund`\n"
                "//! ```\n"
                "//!\n"
                "//! An unterminated fence ends with its comment block:\n"
                "//!\n"
                "//! ```text\n"
                "//! UPSTREAM-MIRROR(set): revm-handler@41.0.0 `revm_handler::Handler::run`\n"
                "\n"
                "/// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 `revm_handler::Handler::refund`\n"
                "fn real() {}\n"})
            self.assertEqual(
                [(entry.file, entry.line, entry.status) for entry in mirrors.find_tags(root)],
                [("fenced.rs", 12, None)],
            )

    def test_prose_wrapped_onto_the_tag_line_names_the_blank_doc_line(self) -> None:
        with tempfile.TemporaryDirectory() as temp:
            root = tagged_tree(temp, {"prose.rs":
                "/// UPSTREAM-MIRROR(copy): revm-handler@41.0.0 "
                "`revm_handler::Handler::refund` we drop\n"
                "/// the legacy refund branch.\n"
                "fn prose() {}\n"})
            [entry] = mirrors.find_tags(root)
            self.assertEqual(entry.status, "malformed")
            self.assertIn("prose", entry.note)
            self.assertIn("blank", entry.note)


class ClassificationTests(unittest.TestCase):
    RETH_INFO = ("rev:aef8d3e", "op-rs/reth")

    @staticmethod
    def mirror(version: str, *, crate: str = "revm-handler", kind: str = "override"):
        return mirrors.Mirror(kind, crate, version, "upstream::symbol", "src/file.rs", 10)

    EVM2_COMMIT = "66687c18b34d3bdbb899f5eb7605070615c03475"

    def classify(self, mirror, locked=None, requirements=None, git_revisions=None):
        mirrors.classify(
            [mirror],
            locked=locked or {"revm-handler": {"41.0.0"}},
            reth_info=self.RETH_INFO,
            requirements=requirements or {},
            git_revisions=git_revisions or {"evm2": {self.EVM2_COMMIT}},
        )
        return mirror

    def test_git_package_statuses(self) -> None:
        for version, kind, status in (
            ("rev:66687c1", "copy", "current"),
            ("rev:aef8d3e", "copy", "stale"),
            ("rev:aef8d3e", "port", "frozen"),
            ("rev:66687c18", "copy", "malformed"),
            ("0.1.0", "copy", "malformed"),
            ("v0.1.0", "copy", "malformed"),
        ):
            with self.subTest(version=version, kind=kind):
                mirror = self.mirror(version, crate="evm2", kind=kind)
                self.assertEqual(self.classify(mirror).status, status)
                if status in ("stale", "frozen"):
                    self.assertEqual(mirror.pinned, "rev:66687c1")

    def test_git_package_with_two_locked_commits_is_ambiguous(self) -> None:
        mirror = self.mirror("rev:66687c1", crate="evm2")
        revisions = {"evm2": {self.EVM2_COMMIT, "aef8d3e" + "0" * 33}}
        self.assertEqual(self.classify(mirror, git_revisions=revisions).status, "ambiguous-version")

    def test_rev_token_of_a_cratesio_crate_is_malformed(self) -> None:
        self.assertEqual(self.classify(self.mirror("rev:66687c1")).status, "malformed")

    def test_invalid_cratesio_version_is_malformed(self) -> None:
        self.assertEqual(self.classify(self.mirror("banana")).status, "malformed")
        self.assertEqual(self.classify(self.mirror("41.0.0junk")).status, "malformed")

    def test_duplicate_locked_versions_are_ambiguous(self) -> None:
        mirror = self.mirror("1.8.3", crate="alloy-consensus")
        self.assertEqual(
            self.classify(mirror, {"alloy-consensus": {"1.8.3", "2.1.1"}}).status,
            "ambiguous-version",
        )

    def test_duplicate_locked_versions_resolve_to_the_workspace_range(self) -> None:
        locked = {"alloy-consensus": {"1.8.3", "2.1.1"}}
        # `1.8` selects the 1.x line, which the 2.1.1 tag is then ahead of.
        for requirement, expected in (("2.0.0", "current"), ("1.8", "ahead")):
            with self.subTest(requirement=requirement):
                mirror = self.classify(
                    self.mirror("2.1.1", crate="alloy-consensus"),
                    locked,
                    {"alloy-consensus": requirement},
                )
                self.assertEqual(mirror.status, expected)

    def test_unselective_workspace_requirements_stay_ambiguous(self) -> None:
        locked = {"tiny": {"0.1.0", "0.2.0"}}
        for requirement in ("0", "*", ">=0.1, <0.3", "3.0.0"):
            with self.subTest(requirement=requirement):
                mirror = self.classify(
                    self.mirror("0.2.0", crate="tiny"), locked, {"tiny": requirement}
                )
                self.assertEqual(mirror.status, "ambiguous-version")

    def test_semver_statuses(self) -> None:
        for version, expected in (
            ("40.0.0", "stale"),
            ("41.0.0", "current"),
            ("42.0.0", "ahead"),
        ):
            with self.subTest(version=version):
                self.assertEqual(self.classify(self.mirror(version)).status, expected)

    def test_reth_statuses_and_token_validation(self) -> None:
        current = self.mirror("rev:aef8d3e", crate="reth")
        stale = self.mirror("v2.3.0", crate="reth")
        malformed = self.mirror("garbage", crate="reth")
        mirrors.classify(
            [current, stale, malformed],
            locked={},
            reth_info=self.RETH_INFO,
        )
        self.assertEqual([current.status, stale.status, malformed.status], ["current", "stale", "malformed"])

    def test_reth_release_build_metadata_is_not_ahead(self) -> None:
        mirror = self.mirror("v2.4.0+op.1", crate="reth")
        mirrors.classify(
            [mirror],
            locked={},
            reth_info=("v2.4.0+op.2", "op-rs/reth"),
        )
        self.assertEqual(mirror.status, "stale")

    def test_reth_fork_tag_statuses(self) -> None:
        for pin, verified, expected in (
            ("op-v2.6.0-1", "op-v2.6.0-1", "current"),
            ("op-v2.6.0-1", "op-v2.6.0-0", "stale"),
            ("op-v2.6.0-1", "op-v2.6.0-2", "ahead"),
            ("op-v2.6.0-1", "op-v2.5.2-4", "stale"),
            ("op-v2.6.0-1", "op-v2.7.0-0", "ahead"),
            ("op-v2.6.0-1", "v2.6.0", "stale"),
            ("op-v2.6.0-1", "rev:aef8d3e", "stale"),
            ("op-1a2b3c4d5e6f-1", "op-1a2b3c4d5e6f-0", "stale"),
            ("op-1a2b3c4d5e6f-1", "op-1a2b3c4d5e6f-2", "ahead"),
            ("op-1a2b3c4d5e6f-1", "op-9f8e7d6c5b4a-5", "stale"),
            ("op-1a2b3c4d5e6f-1", "op-v2.6.0-0", "stale"),
            ("op-v2.6.0-1", "op-1a2b3c4d5e6f-0", "stale"),
        ):
            with self.subTest(pin=pin, verified=verified):
                mirror = self.mirror(verified, crate="reth")
                mirrors.classify([mirror], locked={}, reth_info=(pin, "ethereum-optimism/reth"))
                self.assertEqual(mirror.status, expected)

    def test_port_statuses_for_cratesio_and_reth(self) -> None:
        crates_current = self.mirror("41.0.0", kind="port")
        crates_frozen = self.mirror("40.0.0", kind="port")
        reth_current = self.mirror("rev:aef8d3e", crate="reth", kind="port")
        reth_frozen = self.mirror("v1.11.3", crate="reth", kind="port")
        entries = [crates_current, crates_frozen, reth_current, reth_frozen]
        mirrors.classify(
            entries,
            locked={"revm-handler": {"41.0.0"}},
            reth_info=self.RETH_INFO,
        )
        self.assertEqual(
            [entry.status for entry in entries],
            ["current", "frozen", "current", "frozen"],
        )
        self.assertEqual(mirrors.select_mirrors(entries, stale_only=True), [])

    def test_port_ahead_of_the_pin_is_an_error(self) -> None:
        crates_io = self.mirror("42.0.0", kind="port")
        self.assertEqual(self.classify(crates_io).status, "ahead")

        reth = self.mirror("v2.5.0", crate="reth", kind="port")
        mirrors.classify([reth], locked={}, reth_info=("v2.4.0", "op-rs/reth"))
        self.assertEqual(reth.status, "ahead")

    def test_stale_only_excludes_frozen_and_errors(self) -> None:
        entries = []
        for status in ("current", "stale", "frozen", "malformed", "ahead", "unknown-crate"):
            mirror = self.mirror("41.0.0")
            mirror.status = status
            entries.append(mirror)
        self.assertEqual(
            [mirror.status for mirror in mirrors.select_mirrors(entries, stale_only=True)],
            ["stale"],
        )

    def test_reth_member_crate_with_a_pin_token_names_the_family(self) -> None:
        for version in ("rev:aef8d3e", "v2.4.0", "pre-24284"):
            with self.subTest(version=version):
                mirror = self.mirror(version, crate="reth-provider")
                self.assertEqual(self.classify(mirror).status, "malformed")
                self.assertIn("git-pinned family", mirror.note)

    def test_reth_named_cratesio_crates_keep_their_semver(self) -> None:
        mirror = self.mirror("1.7.0", crate="reth-codecs")
        self.assertEqual(self.classify(mirror, {"reth-codecs": {"1.7.0"}}).status, "current")

    def test_check_output_names_bad_tag(self) -> None:
        bad = self.mirror("banana")
        stdout = io.StringIO()
        stderr = io.StringIO()
        with (
            mock.patch.object(mirrors, "find_tags", return_value=[bad]),
            mock.patch.object(mirrors, "locked_versions", return_value={"revm-handler": {"41.0.0"}}),
            mock.patch.object(mirrors, "reth_pin", return_value=self.RETH_INFO),
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            self.assertEqual(mirrors.main(["--check"]), 1)
        self.assertIn("src/file.rs:10", stdout.getvalue())
        self.assertIn("tag(s) need fixing", stderr.getvalue())

    def test_check_status_policy(self) -> None:
        expectations = {
            "malformed": 1,
            "ahead": 1,
            "unknown-crate": 1,
            "ambiguous-version": 1,
            "stale": 0,
            "frozen": 0,
            "current": 0,
        }
        for status, expected in expectations.items():
            with self.subTest(status=status):
                entry = self.mirror("41.0.0")
                entry.status = mirrors.Status(status)
                with (
                    mock.patch.object(mirrors, "find_tags", return_value=[entry]),
                    mock.patch.object(mirrors, "classify", return_value=[entry]),
                    redirect_stdout(io.StringIO()),
                    redirect_stderr(io.StringIO()),
                ):
                    self.assertEqual(mirrors.main(["--check"]), expected)

    def test_stale_check_includes_bad_diagnostics(self) -> None:
        bad = self.mirror("41.0.0")
        bad.status = mirrors.Status.AHEAD
        with (
            mock.patch.object(mirrors, "find_tags", return_value=[bad]),
            mock.patch.object(mirrors, "classify", return_value=[bad]),
            redirect_stdout(stdout := io.StringIO()),
            redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(mirrors.main(["--stale-only", "--check"]), 1)
        self.assertIn("src/file.rs:10", stdout.getvalue())

    def test_check_fails_when_the_tree_has_no_tags(self) -> None:
        with (
            mock.patch.object(mirrors, "find_tags", return_value=[]),
            mock.patch.object(mirrors, "classify", return_value=[]),
            redirect_stdout(io.StringIO()),
            redirect_stderr(stderr := io.StringIO()),
        ):
            self.assertEqual(mirrors.main(["--check"]), 1)
        self.assertIn("no UPSTREAM-MIRROR tags", stderr.getvalue())

    def test_listing_no_tags_is_not_an_error(self) -> None:
        with (
            mock.patch.object(mirrors, "find_tags", return_value=[]),
            mock.patch.object(mirrors, "classify", return_value=[]),
            redirect_stdout(stdout := io.StringIO()),
            redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(mirrors.main([]), 0)
        self.assertIn("0 mirrors", stdout.getvalue())

    def test_check_fails_closed_on_unknown_status(self) -> None:
        unknown = self.mirror("41.0.0")
        unknown.status = "future-status"
        with (
            mock.patch.object(mirrors, "find_tags", return_value=[unknown]),
            mock.patch.object(mirrors, "classify", return_value=[unknown]),
            redirect_stdout(io.StringIO()),
            redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(mirrors.main(["--check"]), 1)


class RealTreeTests(unittest.TestCase):
    """Discovery over the tree itself: a pathspec that stops matching, or a renamed token,
    finds nothing and leaves every other assertion here vacuously true."""

    def test_tree_tags_are_found_and_classify_without_errors(self) -> None:
        found = mirrors.classify(mirrors.find_tags())
        self.assertTrue(found, "no UPSTREAM-MIRROR tags found in the tree")
        successful = {mirrors.Status.CURRENT, mirrors.Status.STALE, mirrors.Status.FROZEN}
        self.assertEqual(
            [
                f"{entry.file}:{entry.line} {entry.status} -- {entry.note}"
                for entry in found
                if entry.status not in successful
            ],
            [],
        )


class JustRecipeTests(unittest.TestCase):
    @unittest.skipUnless(shutil.which("just"), "just is not installed")
    def test_mirrors_recipe_maps_stale_anywhere_in_the_arguments(self) -> None:
        result = subprocess.run(
            [
                "just",
                "--justfile", str(mirrors.RUST_ROOT / "justfile"),
                "--working-directory", str(mirrors.RUST_ROOT),
                "mirrors", "stale", "--json",
            ],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIsInstance(json.loads(result.stdout), list)


REV = "66687c18b34d3bdbb899f5eb7605070615c03475"
OTHER_REV = "1" * 40
UPSTREAM_URL = "https://github.com/alloy-rs/evm2"


class Evm2PinTests(unittest.TestCase):
    def setUp(self) -> None:
        self._temp = tempfile.TemporaryDirectory()
        self.root = Path(self._temp.name)

    def tearDown(self) -> None:
        self._temp.cleanup()

    def write(self, manifest: str, lock_sources: list[str] | None = None) -> None:
        (self.root / "Cargo.toml").write_text(textwrap.dedent(manifest))
        sources = lock_sources if lock_sources is not None else [
            f"git+{UPSTREAM_URL}?rev={REV}#{REV}"
        ]
        (self.root / "Cargo.lock").write_text("".join(
            textwrap.dedent(f"""
                [[package]]
                name = "evm2{'' if index == 0 else f'-{index}'}"
                version = "0.1.0"
                source = "{source}"
            """)
            for index, source in enumerate(sources)
        ))

    def pin(self, status: str = "ahead", repos: dict[str, str] | None = None):
        repos = repos or {}

        def repository(repo: str) -> tuple[str, str]:
            return repos.get(repo, repo), "main"

        with (
            mock.patch.object(mirrors, "github_repository", side_effect=repository),
            mock.patch.object(mirrors, "compare_status", return_value=status) as compare,
        ):
            rev = mirrors.evm2_pin(self.root / "Cargo.toml", [self.root / "Cargo.lock"])
        compare.assert_called_once_with("alloy-rs/evm2", REV, "main")
        return rev

    def write_workspace_pin(self, rev: str = REV) -> None:
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{rev}", default-features = false }}
            alloy-primitives = "1.5"
        """)

    def test_rev_on_the_default_branch_passes(self) -> None:
        self.write_workspace_pin()
        self.assertEqual(self.pin("ahead"), REV)

    def test_rev_identical_to_the_default_branch_passes(self) -> None:
        self.write_workspace_pin()
        self.assertEqual(self.pin("identical"), REV)

    def test_rev_off_the_default_branch_fails(self) -> None:
        # A fork-only commit compares as diverged or behind against upstream's default branch.
        self.write_workspace_pin()
        for status in ("diverged", "behind"):
            with self.subTest(status=status):
                with self.assertRaisesRegex(mirrors.ConfigError, "not on main"):
                    self.pin(status)

    def test_unknown_commit_fails_closed(self) -> None:
        self.write_workspace_pin()
        with (
            mock.patch.object(mirrors, "github_repository", return_value=("alloy-rs/evm2", "main")),
            mock.patch.object(
                mirrors, "compare_status", side_effect=mirrors.ConfigError("HTTP Error 404")
            ),
        ):
            with self.assertRaisesRegex(mirrors.ConfigError, "404"):
                mirrors.evm2_pin(self.root / "Cargo.toml", [self.root / "Cargo.lock"])

    def test_short_rev_fails(self) -> None:
        self.write_workspace_pin(REV[:7])
        with self.assertRaisesRegex(mirrors.ConfigError, "full 40-hex"):
            self.pin()

    def test_tag_or_branch_fails(self) -> None:
        for ref in ('tag = "v0.1.0"', 'branch = "main"', f'rev = "{REV}", branch = "main"'):
            with self.subTest(ref=ref):
                self.write(f"""
                    [workspace.dependencies]
                    evm2 = {{ git = "{UPSTREAM_URL}", {ref} }}
                """)
                with self.assertRaisesRegex(mirrors.ConfigError, "`rev` alone"):
                    self.pin()

    def test_registry_dependency_fails(self) -> None:
        self.write("""
            [workspace.dependencies]
            evm2 = "0.1"
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "git dependency"):
            self.pin()

    def test_sibling_crates_must_pin_the_same_rev(self) -> None:
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}
            evm2-inspectors = {{ git = "{UPSTREAM_URL}", rev = "{OTHER_REV}" }}
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "different revs"):
            self.pin()

    def test_renamed_dependency_on_the_repository_is_checked(self) -> None:
        self.write(f"""
            [workspace.dependencies]
            engine = {{ git = "{UPSTREAM_URL}.git", package = "evm2", rev = "{OTHER_REV}" }}
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "different revs"):
            self.pin()

    def test_patch_through_a_redirecting_repository_passes(self) -> None:
        patch_url = "https://github.com/DaniPopes/evm2"
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}

            [patch."{UPSTREAM_URL}"]
            evm2 = {{ git = "{patch_url}", rev = "{REV}" }}
        """, [f"git+{patch_url}?rev={REV}#{REV}"])
        self.assertEqual(self.pin(repos={"DaniPopes/evm2": "alloy-rs/evm2"}), REV)

    def test_patch_to_another_repository_fails(self) -> None:
        patch_url = "https://github.com/someone/evm2"
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}

            [patch."{UPSTREAM_URL}"]
            evm2 = {{ git = "{patch_url}", rev = "{REV}" }}
        """, [f"git+{patch_url}?rev={REV}#{REV}"])
        with (
            mock.patch.object(
                mirrors, "github_repository", side_effect=lambda repo: (repo, "main")
            ),
            mock.patch.object(mirrors, "compare_status", return_value="ahead"),
        ):
            with self.assertRaisesRegex(mirrors.ConfigError, "someone/evm2 is someone/evm2"):
                mirrors.evm2_pin(self.root / "Cargo.toml", [self.root / "Cargo.lock"])

    def test_patch_with_a_path_fails(self) -> None:
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}

            [patch."{UPSTREAM_URL}"]
            evm2 = {{ path = "../evm2/crates/evm2" }}
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "git dependency"):
            self.pin()

    def test_patch_with_another_rev_fails(self) -> None:
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "{UPSTREAM_URL}", rev = "{REV}" }}

            [patch."{UPSTREAM_URL}"]
            evm2 = {{ git = "https://github.com/DaniPopes/evm2", rev = "{OTHER_REV}" }}
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "different revs"):
            self.pin()

    def test_non_github_source_fails(self) -> None:
        self.write(f"""
            [workspace.dependencies]
            evm2 = {{ git = "https://gitlab.com/alloy-rs/evm2", rev = "{REV}" }}
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "only https://github.com"):
            self.pin()

    def test_every_locked_evm2_package_must_resolve_to_the_rev(self) -> None:
        self.write_workspace_pin()
        self.write(
            (self.root / "Cargo.toml").read_text(),
            [
                f"git+{UPSTREAM_URL}?rev={REV}#{REV}",
                f"git+{UPSTREAM_URL}?rev={OTHER_REV}#{OTHER_REV}",
            ],
        )
        with self.assertRaisesRegex(mirrors.ConfigError, "commits other than the pinned rev"):
            self.pin()

    def test_a_locked_evm2_package_is_required(self) -> None:
        self.write_workspace_pin()
        (self.root / "Cargo.lock").write_text("")
        with self.assertRaisesRegex(mirrors.ConfigError, "no evm2 git source"):
            self.pin()

    def test_missing_pin_fails(self) -> None:
        self.write("""
            [workspace.dependencies]
            alloy-primitives = "1.5"
        """)
        with self.assertRaisesRegex(mirrors.ConfigError, "no evm2 git dependency"):
            self.pin()

    def test_repository_lookup_follows_the_api_and_fails_closed(self) -> None:
        response = io.BytesIO(json.dumps(
            {"full_name": "alloy-rs/evm2", "default_branch": "main"}
        ).encode())
        response.__enter__ = lambda self=response: self  # type: ignore[method-assign]
        response.__exit__ = lambda *args: None  # type: ignore[method-assign]
        with mock.patch.object(mirrors.urllib.request, "urlopen", return_value=response):
            self.assertEqual(
                mirrors.github_repository("DaniPopes/evm2"), ("alloy-rs/evm2", "main")
            )
        with (
            mock.patch.object(
                mirrors.urllib.request, "urlopen", side_effect=OSError("rate limited")
            ) as urlopen,
            mock.patch.object(mirrors.time, "sleep"),
        ):
            with self.assertRaisesRegex(mirrors.ConfigError, "rate limited"):
                mirrors.github_repository("alloy-rs/evm2")
        self.assertEqual(urlopen.call_count, 3)

    @unittest.skipUnless(shutil.which("git"), "git is not installed")
    def test_check_evm2_pin_cli(self) -> None:
        subprocess.run(["git", "init", "-q", str(self.root)], check=True)
        self.write_workspace_pin()
        subprocess.run(["git", "-C", str(self.root), "add", "Cargo.lock"], check=True)
        for status, code in (("ahead", 0), ("diverged", 1)):
            with self.subTest(status=status):
                with (
                    mock.patch.object(mirrors, "RUST_ROOT", self.root),
                    mock.patch.object(
                        mirrors, "github_repository", return_value=("alloy-rs/evm2", "main")
                    ),
                    mock.patch.object(mirrors, "compare_status", return_value=status),
                    redirect_stdout(io.StringIO()),
                    redirect_stderr(io.StringIO()),
                ):
                    self.assertEqual(mirrors.main(["--check-evm2-pin"]), code)


if __name__ == "__main__":
    unittest.main()
