import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("check-op-evm2-parity.py")
GIT_ENV = {
    "GIT_AUTHOR_NAME": "t",
    "GIT_AUTHOR_EMAIL": "t@example.com",
    "GIT_COMMITTER_NAME": "t",
    "GIT_COMMITTER_EMAIL": "t@example.com",
    "GIT_CONFIG_GLOBAL": os.devnull,
    "GIT_CONFIG_NOSYSTEM": "1",
}
OP_REVM = "rust/op-revm/src/handler.rs"
ALLOY_OP_EVM = "rust/alloy-op-evm/src/block/mod.rs"
OP_EVM2 = "rust/op-evm2/src/handler/deposit.rs"


class ParityCheckTest(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.repo = Path(self._tmp.name) / "repo"
        self.repo.mkdir()
        self.git("init", "-q", "-b", "develop")
        for path in (OP_REVM, ALLOY_OP_EVM, OP_EVM2, "rust/op-revm/README.md"):
            self.write(path, "base\n")
        self.git("add", ".")
        self.git("commit", "-q", "-m", "init")
        self.git("checkout", "-q", "-b", "feature")

    def tearDown(self):
        self._tmp.cleanup()

    def git(self, *args, cwd=None):
        out = subprocess.run(
            ["git", *args],
            cwd=cwd or self.repo,
            env={**os.environ, **GIT_ENV},
            check=True,
            capture_output=True,
            text=True,
        )
        return out.stdout.strip()

    def write(self, path, content):
        file = self.repo / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(content)

    def commit(self, *paths, message="change"):
        for path in paths:
            self.write(path, f"{message}\n")
            self.git("add", path)
        self.git("commit", "-q", "--allow-empty", "-m", message)

    def run_check(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), "--base", "develop", *args],
            cwd=self.repo,
            env={**os.environ, **GIT_ENV},
            capture_output=True,
            text=True,
        )

    def assert_passes(self, *args):
        result = self.run_check(*args)
        self.assertEqual(result.returncode, 0, result.stderr)

    def assert_fails(self, *args):
        result = self.run_check(*args)
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("rust/op-evm2", result.stderr)
        self.assertIn("Op-Evm2-Parity: n/a (<reason>)", result.stderr)
        return result.stderr

    def test_unrelated_change_passes(self):
        self.commit("rust/kona/lib.rs", "rust/op-revm/README.md")
        self.assert_passes()

    def test_old_crate_change_alone_fails(self):
        self.commit(OP_REVM)
        self.assertIn(OP_REVM, self.assert_fails())

    def test_alloy_op_evm_change_alone_fails(self):
        self.commit(ALLOY_OP_EVM)
        self.assertIn(ALLOY_OP_EVM, self.assert_fails())

    def test_deleted_old_crate_file_fails(self):
        self.git("rm", "-q", OP_REVM)
        self.git("commit", "-q", "-m", "delete")
        self.assert_fails()

    def test_mirrored_change_passes(self):
        self.commit(OP_REVM)
        self.commit(OP_EVM2, message="mirror")
        self.assert_passes()

    def test_trailer_with_reason_passes(self):
        self.commit(OP_REVM, message="op-revm: tidy\n\nOp-Evm2-Parity: n/a (comment only)")
        self.assert_passes()

    def test_trailer_on_another_commit_passes(self):
        self.commit(OP_REVM)
        self.commit(message="op-evm2: no counterpart\n\nOp-Evm2-Parity: n/a (test helper)")
        self.assert_passes()

    def test_trailer_without_reason_fails(self):
        self.commit(OP_REVM, message="op-revm: tidy\n\nOp-Evm2-Parity: n/a ( )")
        self.assertIn("Op-Evm2-Parity: n/a ( )", self.assert_fails())

    def test_trailer_without_na_form_fails(self):
        self.commit(OP_REVM, message="op-revm: tidy\n\nOp-Evm2-Parity: later")
        self.assert_fails()

    def test_trailer_outside_the_trailer_block_fails(self):
        self.commit(OP_REVM, message="op-revm: tidy\n\nOp-Evm2-Parity: n/a (x)\n\nmore text")
        self.assert_fails()

    def test_trailer_on_the_base_does_not_count(self):
        self.git("checkout", "-q", "develop")
        self.commit(message="base\n\nOp-Evm2-Parity: n/a (old)")
        self.git("checkout", "-q", "feature")
        self.git("merge", "-q", "--no-edit", "develop")
        self.commit(OP_REVM)
        self.assert_fails()

    def test_base_changes_after_the_fork_point_are_ignored(self):
        self.commit("rust/kona/lib.rs")
        self.git("checkout", "-q", "develop")
        self.commit(OP_REVM, message="landed")
        self.git("checkout", "-q", "feature")
        self.assert_passes()

    def add_origin(self):
        origin = Path(self._tmp.name) / "origin.git"
        self.git("init", "-q", "--bare", str(origin))
        self.git("remote", "add", "origin", str(origin))
        return origin

    def queue_entry(self, pr, base, *paths, message):
        """Squashes the paths into one commit on `base`, as a merge-queue entry of PR `pr`."""
        base_sha = self.git("rev-parse", base)
        branch = f"gh-readonly-queue/develop/pr-{pr}-{base_sha}"
        self.git("checkout", "-q", "-b", branch, base_sha)
        self.commit(*paths, message=message)
        return branch

    def push_pr(self, pr):
        self.git("push", "-q", "origin", f"feature:refs/pull/{pr}/head")

    def test_merge_queue_reads_trailers_from_the_pr_head(self):
        self.add_origin()
        self.commit(OP_REVM, message="op-revm: tidy\n\nOp-Evm2-Parity: n/a (comment only)")
        self.push_pr(7)
        branch = self.queue_entry(7, "develop", OP_REVM, message="op-revm: tidy (#7)")
        self.assert_passes("--branch", branch)

    def test_merge_queue_without_a_pr_trailer_fails(self):
        self.add_origin()
        self.commit(OP_REVM)
        self.push_pr(7)
        branch = self.queue_entry(7, "develop", OP_REVM, message="op-revm: tidy (#7)")
        self.assert_fails("--branch", branch)

    def test_merge_queue_takes_the_files_from_its_own_entry(self):
        # An earlier entry of the same queue group changes op-revm; this entry does not.
        self.add_origin()
        self.commit("rust/kona/lib.rs")
        self.push_pr(8)
        self.queue_entry(7, "develop", OP_REVM, message="op-revm: tidy (#7)")
        branch = self.queue_entry(8, "HEAD", "rust/kona/lib.rs", message="kona: tidy (#8)")
        self.assert_passes("--branch", branch)

    def test_merge_queue_ignores_files_the_pr_head_gained_later(self):
        self.add_origin()
        self.commit(OP_REVM)
        branch = self.queue_entry(7, "develop", OP_REVM, message="op-revm: tidy (#7)")
        self.git("checkout", "-q", "feature")
        self.commit(OP_EVM2, message="mirror")
        self.push_pr(7)
        self.git("checkout", "-q", branch)
        self.assert_fails("--branch", branch)

    def test_merge_queue_fetch_failure_is_not_a_parity_failure(self):
        self.add_origin()
        branch = self.queue_entry(9, "develop", OP_REVM, message="op-revm: tidy (#9)")
        result = self.run_check("--branch", branch)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertIn("not an op-evm2 parity failure", result.stderr)

    def test_unexpected_queue_branch_name_is_an_error(self):
        self.commit(OP_REVM)
        result = self.run_check("--branch", "gh-readonly-queue/develop/pr-7")
        self.assertEqual(result.returncode, 2, result.stderr)

    def test_non_queue_branch_checks_head(self):
        self.commit(OP_REVM)
        self.assert_fails("--branch", "seb/feature")


if __name__ == "__main__":
    unittest.main()
