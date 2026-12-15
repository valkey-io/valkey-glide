"""Run the release workflows' actual validation blocks in isolated repositories."""

import os
from pathlib import Path
import subprocess
import unittest

from worktree_fixture import ROOT, GitRepoTestCase


def workflow_step(workflow, name):
    lines = (ROOT / ".github/workflows" / workflow).read_text().splitlines()
    start = lines.index("            - name: " + name)
    start = (
        next(i for i in range(start, len(lines)) if lines[i] == "              run: |")
        + 1
    )
    end = start
    while end < len(lines) and (
        not lines[end].strip() or lines[end].startswith("                  ")
    ):
        end += 1
    return "\n".join(line[18:] for line in lines[start:end])


VALIDATORS = {
    "pypi-binary": workflow_step(
        "pypi-cd.yml", "Validate worktree changes from PyPI binary build"
    ),
    "pypi-async": workflow_step(
        "pypi-cd.yml", "Validate worktree changes from async PyPI packaging"
    ),
    "pypi-sync": workflow_step(
        "pypi-cd.yml", "Validate worktree changes from sync PyPI packaging"
    ),
    "npm-assembly": workflow_step(
        "npm-cd.yml", "Validate npm package assembly changes"
    ),
    "npm-rc": workflow_step(
        "npm-cd.yml", "Validate release-candidate worktree changes"
    ),
    "ort": workflow_step(
        "ort.yml", "Validate attribution changes stay within declared scope"
    ),
}
# The step stages go/ before validating; the tests stage their own changes instead.
VALIDATORS["go-release"] = workflow_step(
    "go-cd.yml", "Stage and validate generated release files"
).split("git add -f go\n")[1]
# Exercise the function without starting a benchmark or editing its module.
VALIDATORS["go-benchmark"] = (
    workflow_step("go-cd.yml", "test newly released go client").split(
        "# change go/benchmarks/go.mod"
    )[0]
    + "\nvalidate_benchmark_changes\n"
)
ATTRIBUTIONS = {
    "PYTHON_ASYNC_ATTRIBUTIONS": "python/glide-async/THIRD_PARTY_LICENSES_PYTHON_ASYNC",
    "PYTHON_SYNC_ATTRIBUTIONS": "python/glide-sync/THIRD_PARTY_LICENSES_PYTHON_SYNC",
    "NODE_ATTRIBUTIONS": "node/THIRD_PARTY_LICENSES_NODE",
    "RUST_ATTRIBUTIONS": "glide-core/THIRD_PARTY_LICENSES_RUST",
    "JAVA_ATTRIBUTIONS": "java/THIRD_PARTY_LICENSES_JAVA",
    "GO_ATTRIBUTIONS": "go/THIRD_PARTY_LICENSES_GO",
}
PYPROJECTS = [
    "python/glide-async/pyproject.toml",
    "python/glide-shared/pyproject.toml",
    "python/glide-sync/pyproject.toml",
]
# Every allowlist entry, with one concrete path standing in for each pattern entry.
ALLOWED_TRACKED = {
    "pypi-binary": [
        "ffi/.cargo/config.toml",
        "python/.gitignore",
        "python/glide-async/.cargo/config.toml",
        *PYPROJECTS,
        "python/glide-shared/glide_shared/protobuf/response_pb2.py",
        "python/glide-shared/glide_shared/protobuf/response_pb2.pyi",
        "python/glide-async/.gitignore",
        "python/glide-sync/.gitignore",
    ],
    "pypi-async": PYPROJECTS,
    "pypi-sync": PYPROJECTS,
    "npm-assembly": [
        "node/npm/glide/package.json",
        "node/npm/linux-x64-gnu/package.json",
        "node/npm/linux-x64-gnu/README.md",
        "node/npm/linux-x64-gnu/LICENSE",
    ],
    "npm-rc": [
        "utils/release-candidate-testing/node/package.json",
        "utils/release-candidate-testing/node/package-lock.json",
    ],
    "ort": list(ATTRIBUTIONS.values()),
    "go-benchmark": ["go/benchmarks/go.mod", "go/benchmarks/go.sum"],
    "go-release": [
        "go/.gitignore",
        "go/lib.h",
        "go/tools.go",
        "go/internal/protobuf/response.pb.go",
        "go/rustbin/x86_64-unknown-linux-gnu/libglide_ffi.a",
    ],
}


class ReleaseWorktreeChecksTests(GitRepoTestCase):
    def populate(self):
        self.env = dict(os.environ, GITHUB_WORKSPACE=str(self.repo), **ATTRIBUTIONS)
        self.copy_from_root(
            ".gitignore",
            "node/.gitignore",
            "python/.gitignore",
            "go/.gitignore",
            ".github/scripts/changed-paths.sh",
        )
        for name in (
            "ffi/.cargo/config.toml",
            "python/glide-async/.cargo/config.toml",
            *PYPROJECTS,
            "utils/release-candidate-testing/node/package.json",
            "go/benchmarks/go.mod",
            *ATTRIBUTIONS.values(),
        ):
            self.write(name, "original\n")
        self.write("unrelated-source.txt", "original\n")

    def validate(self, policy, expected=0):
        before = self.git("status", "--porcelain=v1")
        result = subprocess.run(
            ["bash", "-eo", "pipefail", "-c", VALIDATORS[policy]],
            cwd=self.repo,
            env=self.env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(
            result.returncode, expected, f"{policy}: {result.stdout}{result.stderr}"
        )
        self.assertEqual(self.git("status", "--porcelain=v1"), before)
        return result.stdout

    def test_clean_repositories_pass(self):
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                self.validate(policy)

    def test_expected_tracked_changes_pass(self):
        tracked = set(self.git("ls-files").splitlines())
        for policy, paths in ALLOWED_TRACKED.items():
            for path in paths:
                with self.subTest(policy=policy, path=path):
                    # The release steps force-add gitignored outputs, so stage each one.
                    self.write(path, "changed\n")
                    self.git("add", "-f", path)
                    try:
                        self.assertIn(path, self.status())
                        self.validate(policy)
                    finally:
                        self.git("reset", "-q", "--", path)
                        if path in tracked:
                            self.git("restore", path)
                        else:
                            (self.repo / path).unlink()

    def test_unrelated_tracked_changes_fail(self):
        self.write("unrelated-source.txt", "changed\n")
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                self.validate(policy, expected=1)

    def test_unrelated_untracked_files_fail(self):
        self.write("unexpected-generated.txt")
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                self.assertIn(
                    "unexpected-generated.txt", self.validate(policy, expected=1)
                )

    def test_staged_change_reverted_in_worktree_fails(self):
        self.write("unrelated-source.txt", "changed\n")
        self.git("add", "unrelated-source.txt")
        self.write("unrelated-source.txt", "original\n")
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                self.assertIn(
                    "unrelated-source.txt", self.validate(policy, expected=1)
                )

    def test_unreadable_repository_fails(self):
        outside = self.new_directory()
        (outside / ".github/scripts").mkdir(parents=True)
        (outside / ".github/scripts/changed-paths.sh").write_text(
            (ROOT / ".github/scripts/changed-paths.sh").read_text()
        )
        env = dict(self.env, GITHUB_WORKSPACE=str(outside))
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                result = subprocess.run(
                    ["bash", "-eo", "pipefail", "-c", VALIDATORS[policy]],
                    cwd=outside,
                    env=env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 128, f"{policy}: {result.stdout}")

    def test_ignored_build_artifacts_pass(self):
        self.write("ffi/target/generated.txt")
        self.write("python/glide-sync/dist/package.tar.gz")
        self.write("node/node_modules/package/index.js")
        for policy in VALIDATORS:
            with self.subTest(policy=policy):
                self.validate(policy)

    def test_python_binary_packaging_outputs_pass(self):
        ignore = (self.repo / "python/.gitignore").read_text()
        self.write(
            "python/.gitignore",
            "\n".join(line for line in ignore.splitlines() if "pb2.py" not in line),
        )
        for proto in ("command_request", "connection_request", "response", "added"):
            for suffix in ("py", "pyi"):
                self.write(
                    f"python/glide-shared/glide_shared/protobuf/{proto}_pb2.{suffix}"
                )
        for client in ("glide-sync", "glide-async"):
            (self.repo / "python" / client / ".gitignore").symlink_to("../.gitignore")
        self.validate("pypi-binary")
        self.write("python/glide-shared/glide_shared/protobuf/unexpected.py")
        self.validate("pypi-binary", expected=1)

    def test_python_binary_interpreter_download_fails(self):
        self.write("pypy3.11-v7.3.19-macos_arm64.tar.bz2")
        self.assertIn(
            "pypy3.11-v7.3.19-macos_arm64.tar.bz2",
            self.validate("pypi-binary", expected=1),
        )

    def test_npm_assembly_outputs_pass(self):
        self.write("node/npm/glide/package.json")
        self.write("node/npm/glide/build-ts/index.js")
        for platform in (
            "darwin-arm64",
            "darwin-x64",
            "linux-arm64-gnu",
            "linux-arm64-musl",
            "linux-x64-gnu",
            "linux-x64-musl",
            "win32-x64-msvc",
            "linux-riscv64-gnu",
        ):
            for name in ("LICENSE", "README.md"):
                self.write(f"node/npm/{platform}/{name}")
        self.validate("npm-assembly")
        self.write("node/npm/linux-x64-gnu/unexpected.txt")
        self.validate("npm-assembly", expected=1)

    def test_go_release_benchmark_writes_results_outside_checkout(self):
        # Release tags remove go/.gitignore, so its usual benchmark result ignore
        # rule is absent. The release command must select an external result file.
        (self.repo / "go/.gitignore").unlink()
        self.commit("release fixture")
        command = workflow_step("go-cd.yml", "test newly released go client")
        self.assertIn(
            '-resultsFile "$RUNNER_TEMP/go-release-benchmark-results.json"', command
        )
        self.validate("go-benchmark")
        self.write("go/benchmarks/results/go-results.json")
        self.validate("go-benchmark", expected=1)

    def test_collector_lists_untracked_files_from_a_subdirectory(self):
        self.write("go/untracked.txt")
        self.write("node/untracked.txt")
        result = subprocess.run(
            ["bash", str(self.repo / ".github/scripts/changed-paths.sh")],
            cwd=self.repo / "go",
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertEqual(
            result.stdout.split("\0")[:-1], ["go/untracked.txt", "node/untracked.txt"]
        )

    def test_go_release_staged_rename_into_allowed_path_fails(self):
        self.write("go/client.go", "original\n")
        self.commit("go source")
        (self.repo / "go/rustbin").mkdir()
        self.git("mv", "go/client.go", "go/rustbin/client.go")
        self.assertIn("\n  go/client.go\n", self.validate("go-release", expected=1))

    def test_ort_enforcement_only_fails_on_worktree_violations(self):
        code = workflow_step(
            "ort.yml", "Enforce worktree and attribution scope outcomes"
        )
        for clean, scope, expected in (
            ("failure", "skipped", 1),
            ("success", "failure", 1),
            ("success", "success", 0),
            ("skipped", "skipped", 0),
        ):
            with self.subTest(clean=clean, scope=scope):
                env = dict(
                    self.env, CLEAN_TREE_OUTCOME=clean, ATTRIBUTION_SCOPE_OUTCOME=scope
                )
                result = subprocess.run(
                    ["bash", "-e", "-c", code], env=env, capture_output=True, text=True
                )
                self.assertEqual(result.returncode, expected)


if __name__ == "__main__":
    unittest.main()
