"""Verify Windows wheel packaging permits only its declared source edits."""

from pathlib import Path
import subprocess
import unittest

from worktree_fixture import GitRepoTestCase

SCRIPT = Path(__file__).with_name("validate-python-windows-changes.sh").resolve()


class ValidatePythonWindowsChangesTests(GitRepoTestCase):
    def populate(self):
        self.write(".gitignore", "target/\nwheels/\n")
        for package in ("glide-async", "glide-sync", "glide-shared"):
            self.write(f"python/{package}/pyproject.toml", 'dynamic = ["version"]\n')

    def validate(self, expected=0, cwd=None):
        result = subprocess.run(
            ["bash", str(SCRIPT)], cwd=cwd or self.repo, capture_output=True, text=True
        )
        self.assertEqual(result.returncode, expected, result.stdout + result.stderr)
        return result.stdout

    def test_clean_and_ignored_artifacts_pass(self):
        self.write("target/native.dll", "binary")
        self.write("python/glide-sync/wheels/client.whl", "wheel")
        self.validate()

    def test_preparation_edits_pass_staged_and_unstaged(self):
        for package in ("glide-async", "glide-sync", "glide-shared"):
            self.write(f"python/{package}/pyproject.toml", 'version = "0.1.0"\n')
        for package in ("glide-async", "glide-sync"):
            self.write(f"python/{package}/.gitignore", "build/\n")
        self.git("add", "python/glide-async/pyproject.toml")
        self.validate()

    def test_unexpected_tracked_edit_is_rejected_without_modifying_state(self):
        self.write(".gitignore", "# changed\n")
        before = self.git("status", "--porcelain=v1")
        self.assertIn(".gitignore", self.validate(expected=1))
        self.assertEqual(self.git("status", "--porcelain=v1"), before)

    def test_unexpected_generated_source_is_rejected(self):
        self.write("python/glide-sync/glide_sync/unexpected.py", "generated")
        self.assertIn(
            "?? python/glide-sync/glide_sync/unexpected.py", self.validate(expected=1)
        )

    def test_unexpected_lockfile_is_rejected(self):
        self.write("ffi/Cargo.lock", "changed")
        self.assertIn("ffi/Cargo.lock", self.validate(expected=1))

    def test_unreadable_repository_is_rejected(self):
        self.validate(cwd=self.new_directory(), expected=128)


if __name__ == "__main__":
    unittest.main()
