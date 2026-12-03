"""Exercise the RC allowlist in isolated Git repositories (no server required)."""

from pathlib import Path
import subprocess
import unittest

from worktree_fixture import GitRepoTestCase

SCRIPT = Path(__file__).with_name("validate-go-rc-changes.sh").resolve()


class ValidateGoRcChangesTests(GitRepoTestCase):
    def populate(self):
        self.write(".gitignore", "ignored/\n")
        self.write("go/go.mod", "module example\n")
        self.write("go/go.sum", "original\n")
        self.write("go/benchmarks/go.mod", "module example/benchmarks\n")
        self.write("go/benchmarks/go.sum", "original\n")
        self.write("go/integTest/other_test.go", "package test\n")
        self.write("utils/cluster_manager.py", "# original\n")

    def run_script(self, argument="Go RC workload", expected=0, cwd=None):
        result = subprocess.run(
            ["bash", str(SCRIPT), argument],
            cwd=cwd or self.repo,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result.stdout

    def test_clean_and_ignored_files_pass(self):
        self.write("ignored/artifact", "generated\n")
        self.run_script()

    def test_declared_changes_pass_staged_and_unstaged(self):
        self.write("go/go.mod", "updated\n")
        self.write("go/go.sum", "updated\n")
        self.git("add", "go/go.mod")
        self.run_script()

    def test_integ_test_edit_is_rejected(self):
        self.write("go/integTest/other_test.go", "changed\n")
        self.assertIn("go/integTest/other_test.go", self.run_script(expected=1))

    def test_benchmark_rc_module_changes_pass_but_other_benchmark_edits_fail(self):
        # rc-test.sh also switches the benchmark module to the published RC.
        self.write("go/benchmarks/go.mod", "module example/benchmarks-rc\n")
        self.write("go/benchmarks/go.sum", "updated\n")
        self.git("add", "go/benchmarks/go.mod")
        self.run_script()
        self.write("go/benchmarks/unexpected.go", "package benchmarks\n")
        self.assertIn("?? go/benchmarks/unexpected.go", self.run_script(expected=1))

    def test_new_go_file_is_rejected(self):
        self.write("go/integTest/new_test.go", "package test\n")
        self.assertIn("?? go/integTest/new_test.go", self.run_script(expected=1))

    def test_cluster_manager_edit_is_rejected(self):
        self.write("utils/cluster_manager.py", "# changed\n")
        self.assertIn("utils/cluster_manager.py", self.run_script(expected=1))

    def test_unexpected_tracked_change_reports_label_and_preserves_state(self):
        self.write(".gitignore", "# changed\n")
        self.git("add", ".gitignore")
        before = self.git("status", "--porcelain=v1")
        output = self.run_script("Go RC script", expected=1)
        self.assertIn("Unexpected worktree changes after Go RC script:", output)
        self.assertIn("Unexpected paths (first 200 entries):\n  .gitignore", output)
        self.assertEqual(self.git("status", "--porcelain=v1"), before)

    def test_unexpected_untracked_change_is_rejected(self):
        self.write("artifact.txt", "generated\n")
        self.assertIn("?? artifact.txt", self.run_script(expected=1))

    def test_deleted_unexpected_file_is_rejected(self):
        (self.repo / ".gitignore").unlink()
        self.run_script(expected=1)

    def test_unreadable_repository_is_rejected(self):
        self.run_script(cwd=self.new_directory(), expected=128)


if __name__ == "__main__":
    unittest.main()
