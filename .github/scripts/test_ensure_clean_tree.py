"""Run the composite clean-tree guard against real temporary Git repositories."""

import os
from pathlib import Path
import subprocess
import unittest

from worktree_fixture import GitRepoTestCase

ACTION = Path(__file__).parents[1] / "actions/ensure-clean-tree/action.yml"
SCRIPT = "\n".join(
    line[14:]
    for line in ACTION.read_text().split("          run: |\n", 1)[1].splitlines()
)


class CleanTreeTests(GitRepoTestCase):
    def populate(self):
        self.write(".gitignore", "ignored\n")
        self.write("tracked", "original\n")

    def guard(self, expected):
        # A stale stat entry makes a plain `git status` rewrite the index.
        os.utime(self.repo / "tracked", (0, 0))
        index = (self.repo / ".git/index").read_bytes()
        before = self.status()
        result = subprocess.run(
            ["bash", "-c", SCRIPT],
            cwd=self.repo,
            env=dict(os.environ, INPUT_CONTEXT="fixture operation"),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, expected, result.stderr)
        if expected:
            self.assertIn("Context: fixture operation", result.stdout)
            self.assertIn("Worktree status", result.stdout)
        self.assertEqual(before, self.status())
        self.assertEqual(index, (self.repo / ".git/index").read_bytes())

    def test_clean_passes(self):
        self.guard(0)

    def test_ignored_file_passes(self):
        self.write("ignored", "artifact")
        self.guard(0)

    def test_untracked_file_fails(self):
        self.write("untracked", "artifact")
        self.guard(1)

    def test_modified_file_fails(self):
        self.write("tracked", "changed")
        self.guard(1)

    def test_staged_change_fails(self):
        self.write("tracked", "changed")
        self.git("add", "tracked")
        self.guard(1)

    def test_unreadable_repository_fails(self):
        result = subprocess.run(
            ["bash", "-c", SCRIPT],
            cwd=self.new_directory(),
            env=dict(os.environ, INPUT_CONTEXT="fixture operation"),
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 128, result.stderr)


if __name__ == "__main__":
    unittest.main()
