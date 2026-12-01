"""Shared temporary-repository fixture for the worktree validator tests."""

from pathlib import Path
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class GitRepoTestCase(unittest.TestCase):
    """A test case backed by a fresh Git repository under a temporary directory.

    Subclasses populate the tree in ``populate`` and ``setUp`` commits it as the
    fixture. ``new_repo`` replaces the repository mid-test for cases that need
    several independent trees.
    """

    def setUp(self):
        self.new_repo()
        self.populate()
        self.commit("fixture")

    def populate(self):
        """Write the files that ``setUp`` commits as the fixture."""

    def new_repo(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.repo = Path(temp.name)
        self.git("init", "-q")

    def new_directory(self):
        """A temporary directory outside any Git repository."""
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        return Path(temp.name)

    def write(self, name, content="generated\n"):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(content, bytes):
            path.write_bytes(content)
        else:
            path.write_text(content)

    def copy_from_root(self, *names):
        for name in names:
            self.write(name, (ROOT / name).read_text())

    def git(self, *args):
        return subprocess.run(
            ["git", *args], cwd=self.repo, check=True, capture_output=True, text=True
        ).stdout

    def commit(self, message):
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            message,
        )

    def status(self):
        return self.git("status", "--porcelain=v1", "--untracked-files=all")
