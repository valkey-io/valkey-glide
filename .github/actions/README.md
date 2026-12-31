# Shared GitHub Actions for valkey-glide Ecosystem

This directory contains composite actions shared across valkey-glide language repositories (valkey-glide-csharp, valkey-glide-php, valkey-glide-ruby). These actions provide consistent CI/CD infrastructure and reduce duplication.

## Table of Contents

- [Prerequisites](#prerequisites)
- [Available Actions](#available-actions)
  - [install-shared-dependencies](#install-shared-dependencies)
  - [install-engine](#install-engine)
  - [start-valkey-docker](#start-valkey-docker)
  - [install-rust](#install-rust)
  - [install-protoc](#install-protoc)
  - [install-zig](#install-zig)
  - [ensure-clean-tree](#ensure-clean-tree)
- [Platform Support Matrix](#platform-support-matrix)
- [Submodule Configuration](#submodule-configuration)
- [Reusable Workflows](#reusable-workflows)
- [Version Pinning](#version-pinning)

## Prerequisites

Language repositories must add valkey-glide as a git submodule to use these shared actions:

```bash
# Add submodule (one-time setup)
git submodule add https://github.com/valkey-io/valkey-glide.git

# Initialize and update submodule
git submodule update --init --recursive
```

## Available Actions

### install-shared-dependencies (Main Repo Only)

> **Note:** This action is for **internal use in the main valkey-glide repository only**. It cannot be used directly from external repos via submodule because it internally references sibling actions with relative paths that won't resolve correctly from the caller's workspace.
>
> **For external repos:** Create your own local `install-shared-dependencies` wrapper that calls the individual shared actions. See [Creating a Local Wrapper for External Repos](#creating-a-local-wrapper-for-external-repos) below.

Installs platform-specific dependencies for valkey-glide builds. This is the primary action for setting up build environments across different platforms.

**Location:** `.github/actions/install-shared-dependencies/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `os` | Yes | - | The current operating system (e.g., `ubuntu`, `macos`, `windows`, `amazon-linux`) |
| `rust-toolchain` | No | `stable` | Rust toolchain to install (e.g., `1.88.0`, `stable`) |
| `target` | No | `x86_64-unknown-linux-gnu` | Build target (e.g., `x86_64-unknown-linux-gnu`, `aarch64-apple-darwin`) |
| `engine-version` | No | `''` | Valkey engine version to install (optional) |
| `language` | No | - | The language being built (optional, for language-specific setup) |
| `protoc-version` | No | `install-protoc`'s default on non-musl targets | Request a specific protoc release. On musl, set this input to run the installer. |
| `github-token` | Yes | - | GitHub token for API access (typically `${{ secrets.GITHUB_TOKEN }}`) |

#### Behavior

- **Ubuntu/Debian:** Installs `git`, `gcc`, `pkg-config`, `openssl`, `libssl-dev` via `apt`
- **Amazon Linux:** Installs `gcc`, `pkgconfig`, `openssl`, `openssl-devel`, and other build tools via `yum`
- **Alpine/MUSL:** Installs `protobuf-dev`, `musl-dev`, `make`, `gcc`, `openssl`, `openssl-dev`, and Rust via `apk`
- **Windows:** Sets up WSL with Ubuntu 22.04 and Python
- **Windows ARM64:** Skips Valkey server installation (platform limitation)

---

### install-engine

Installs and caches a specific Valkey server version for testing. The cache key uses the resolved Valkey commit, target platform, and runner image.

**Location:** `.github/actions/install-engine/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `engine-version` | Yes | - | Valkey version to install (e.g., `9.0`, `8.1`) |
| `target` | Yes | - | Target toolchain (e.g., `x86_64-unknown-linux-gnu`) |

#### Behavior

- Resolves branches and tags to a commit SHA before looking up cached binaries
- Restores from cache if available, otherwise builds from source
- On macOS, builds against Homebrew `openssl@3` (installing it if missing)
- Rebuilds from source when a restored binary cannot run on the current image
- Creates backward-compatible symlinks (`redis-*` → `valkey-*`)
- Adds binaries to `PATH`
- Uses WSL shell on Windows, bash on other platforms

#### Cache Key Format

```
valkey-{commit}-{target}-{image}
```

`{commit}` is the full Valkey commit SHA. `{image}` includes the runner OS version and architecture, with an additional `-openssl3` suffix on macOS or `-openssl` on Alpine.

For example, Valkey 7.2.5 on Ubuntu 24.04 x86_64 uses this key.

`valkey-`[`26388270f197bce84817eea0a73d687d58442654`](https://github.com/valkey-io/valkey/commit/26388270f197bce84817eea0a73d687d58442654)`-x86_64-unknown-linux-gnu-ubuntu24.04-x86_64`

#### Example Usage

```yaml
jobs:
  test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install Valkey
        uses: ./valkey-glide/.github/actions/install-engine
        with:
          engine-version: '9.0'
          target: x86_64-unknown-linux-gnu

      - name: Verify installation
        run: valkey-server --version
```

---

### start-valkey-docker

Starts standalone and cluster Valkey servers with modules (Search, JSON, Bloom, LDAP) using Docker containers.

**Location:** `.github/actions/start-valkey-docker/action.yml`

> **Note:** This action requires Linux. It uses `--network host` which is not supported on macOS or Windows Docker.

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `engine-version` | Yes | - | Valkey engine version (e.g., `9.1`) |
| `cluster-port-start` | No | `8001` | Starting port for cluster nodes (uses 6 consecutive ports) |
| `image` | No | pinned `valkey/valkey-bundle` tag | Override the Docker image tag; leave unset unless reproducing against a different module version |

#### Environment Variables Read

| Variable | Default | Description |
|----------|---------|-------------|
| `SEARCH_MODULE_ARGS` | empty | Extra arguments appended to the Search module's `loadmodule` line on the standalone server and every cluster node, for example `--emulate-release 1.3.0`. Use the bare config name (`emulate-release`), not `search.emulate-release`. Set it in the `env:` of the step that uses this action. |

#### Outputs

| Name | Description |
|------|-------------|
| `standalone-endpoint` | Standalone server endpoint (e.g., `localhost:6389`) |
| `cluster-endpoints` | Comma-separated cluster node endpoints |

#### Environment Variables Set

| Variable | Example Value | Description |
|----------|---------------|-------------|
| `MODULES_STANDALONE_ENDPOINT` | `localhost:6389` | Standalone server endpoint |
| `MODULES_CLUSTER_ENDPOINTS` | `localhost:8001,localhost:8002,...` | Comma-separated cluster endpoints |

#### Behavior

- Pulls `valkey/valkey-bundle:9.1.3` Docker image
- Starts a standalone Valkey server with modules on port 6389, bound to loopback
- Starts a 6-node Valkey cluster (3 primaries, 3 replicas) on consecutive ports
- Waits for all servers to be ready (PING returns PONG)
- Fails if any node is missing the `search`, `json`, `bf` or `ldap` module
- Fails with container logs if servers don't start within 15 seconds

#### Example Usage

```yaml
jobs:
  integration-test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Start Valkey servers
        uses: ./valkey-glide/.github/actions/start-valkey-docker
        with:
          engine-version: '9.1'

      - name: Run tests
        run: |
          echo "Standalone: $MODULES_STANDALONE_ENDPOINT"
          echo "Cluster: $MODULES_CLUSTER_ENDPOINTS"
          npm test
```

```yaml
# Custom cluster ports example (to avoid conflicts)
jobs:
  integration-test:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Start Valkey servers on custom ports
        uses: ./valkey-glide/.github/actions/start-valkey-docker
        with:
          engine-version: '9.1'
          cluster-port-start: '9001'

      - name: Run tests
        run: |
          # Cluster uses custom ports, standalone is on default 6389
          valkey-cli -p 6389 PING
          valkey-cli -p 9001 CLUSTER INFO
```

---

### install-rust

Installs a Rust toolchain with rustfmt and clippy components.

**Location:** `.github/actions/install-rust/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `toolchain` | No | `stable` | Rust toolchain to install (e.g., `1.88.0`, `stable`) |
| `target` | No | `x86_64-unknown-linux-gnu` | Build target (e.g., `aarch64-apple-darwin`) |

#### Example Usage

```yaml
jobs:
  lint:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install Rust
        uses: ./valkey-glide/.github/actions/install-rust
        with:
          target: 'x86_64-unknown-linux-gnu'

      - run: cargo fmt --check
```

---

### install-protoc

Installs the protobuf compiler (protoc) by downloading its release zip from GitHub and checking it against a pinned SHA-256. It makes no GitHub API calls, so it doesn't count against the repository's `GITHUB_TOKEN` rate limit. Supported versions are the ones with checksums in `action.yml` (currently `25.1` and `29.1`); to add one, add the SHA-256 of each platform's zip there.

**Location:** `.github/actions/install-protoc/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `github-token` | No | `""` | Unused; kept so existing callers don't need changes |
| `version` | No | `25.1` | protoc release to install (must have pinned checksums) |

#### Example Usage

```yaml
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install protoc
        uses: ./valkey-glide/.github/actions/install-protoc
        with:
          github-token: ${{ secrets.GITHUB_TOKEN }}
```

---

### install-zig

Installs Zig compiler and cargo-zigbuild for cross-compilation on linux-gnu targets.

**Location:** `.github/actions/install-zig/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `target` | No | `x86_64-unknown-linux-gnu` | Rust target triple (used to set `CARGO_ZIGBUILD_TARGET` env var) |

#### Example Usage

```yaml
jobs:
  cross-compile:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install Zig
        uses: ./valkey-glide/.github/actions/install-zig
        with:
          target: 'aarch64-unknown-linux-gnu'
```

---

### ensure-clean-tree

Fails the job if the git worktree is not clean. Place it immediately after any step that could mutate the repository as a side effect (dependency resolution, code generation, lockfile refresh, formatters, test runs) to catch drift that would otherwise go unnoticed.

**Location:** `.github/actions/ensure-clean-tree/action.yml`

#### Inputs

| Name | Required | Default | Description |
|------|----------|---------|-------------|
| `context` | No | `''` | Human-readable description of the preceding operation, printed in the failure message to make the log easier to triage |

#### Behavior

- Runs `git --no-optional-locks status --porcelain=v1 --untracked-files=all` from the workspace root
- Passes silently if the output is empty
- Otherwise prints the `context` (if provided), the first 200 lines of `git status --short`, and remediation hints, then exits `1`
- Exits non-zero (git's own `128`) when git cannot read the repository, so a missing `.git` or an ownership refusal fails the step instead of passing it
- **Untracked files count as dirty.** Any file created by the preceding steps must either be gitignored or live outside the repository (e.g. `$RUNNER_TEMP`), or the check will fail. Modified, deleted, and staged tracked files also fail the check.
- Read-only: never modifies the worktree or index (`--no-optional-locks` stops `git status` from refreshing `.git/index`)
- In a container job that runs as root, install git before `actions/checkout` so the checkout has a `.git` directory, and run `git config --global --add safe.directory "$GITHUB_WORKSPACE"` so git does not refuse the workspace as owned by another user

#### When to Use

Good fits:

- After `cargo build --locked`, `npm ci`, `go mod tidy`, `pip install`, or similar, to prove the committed lockfiles are current
- After `protoc`, `cbindgen`, or other generators, to prove generated sources are checked in
- After lint/format steps run in `--check` mode
- After a test suite, to catch tests that write into the source tree

Poor fits:

- Steps that intentionally modify tracked files as part of a release (version bumps, generated manifests). For those, use a scoped allowlist check instead of this action: collect every changed path with `.github/scripts/changed-paths.sh` (staged changes, unstaged changes and non-ignored untracked files, NUL-separated; it exits non-zero if git cannot read the repository) and fail on any path outside the expected set. Read it from a file rather than a process substitution so a git failure stops the step.
- Jobs where `actions/download-artifact` or similar writes into the repository without a matching `.gitignore` entry. Either ignore the path or download outside the workspace.

#### Example Usage

```yaml
jobs:
  build:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Build
        working-directory: glide-core
        run: cargo build --release --locked

      - name: Ensure build leaves the worktree clean
        uses: ./.github/actions/ensure-clean-tree
        with:
          context: Cargo release build
```

Example failure output:

```
::error::Dirty worktree detected after a mutation-prone operation.
Context: Cargo release build
::group::Worktree status, including untracked files (first 200 entries)
 M Cargo.lock
?? generated/foo.rs
::endgroup::
Modified or deleted tracked files: reproduce the operation locally and commit the regenerated files or lockfiles intentionally.
Untracked files (?? entries): add them to .gitignore if they are build byproducts, or write them outside the repository (e.g. $RUNNER_TEMP).
If the changes are unintended, fix the operation so it leaves the worktree clean.
```

---

## Platform Support Matrix

| Action | Ubuntu | macOS | Windows | Amazon Linux | Alpine/MUSL |
|--------|:------:|:-----:|:-------:|:------------:|:-----------:|
| install-shared-dependencies | ✓ | ✓ | ✓ | ✓ | ✓ |
| install-engine | ✓ | ✓ | ✓ (WSL) | ✓ | ✓ |
| start-valkey-docker | ✓ | ✗ | ✗ | ✓ | ✗ |
| install-rust | ✓ | ✓ | ✓ | ✓ | ✓ |
| install-protoc | ✓ | ✓ | ✓ | ✓ | ✓ |
| install-zig | ✓ | ✓ | ✓ | ✓ | ✓ |
| ensure-clean-tree | ✓ | ✓ | ✓ (bash) | ✓ | ✓ |

**Notes:**
- **Windows:** Uses WSL (Windows Subsystem for Linux) for Valkey server operations
- **Windows ARM64:** Valkey server installation is skipped due to platform limitations
- **start-valkey-docker:** Requires Linux due to Docker host networking requirements
- **Alpine/MUSL:** Shared setup installs Rust separately and runs `install-protoc` only when the caller specifies `protoc-version`.

---

## Submodule Configuration

### Adding the Submodule (Language Repos)

```bash
# Add valkey-glide as a submodule
git submodule add https://github.com/valkey-io/valkey-glide.git

# Commit the submodule addition
git add .gitmodules valkey-glide
git commit -m "Add valkey-glide submodule for shared CI/CD actions"
```

### Updating the Submodule

```bash
# Update to latest main branch
cd valkey-glide
git fetch origin main
git checkout origin/main
cd ..
git add valkey-glide
git commit -m "Update valkey-glide submodule"
```

### Referencing Actions from Language Repos

Language repos reference shared actions using relative paths from the submodule:

```yaml
# In language repo workflow file
steps:
  - uses: actions/checkout@v4
    with:
      submodules: recursive  # Important: checkout submodules!

  - uses: ./valkey-glide/.github/actions/install-shared-dependencies
    with:
      os: ubuntu
      github-token: ${{ secrets.GITHUB_TOKEN }}
```

### Workflow Checkout Configuration

Always checkout with submodules when using shared actions:

```yaml
- uses: actions/checkout@v4
  with:
    submodules: recursive
    # OR
    submodules: true  # For shallow submodule checkout
```

---

## Reusable Workflows

In addition to composite actions, the main repository provides reusable workflows that can be called from language repos:

| Workflow | Description | Location |
|----------|-------------|----------|
| `semgrep.yml` | Semgrep security scanning | `.github/workflows/semgrep.yml` |
| `git-secrets-scan.yml` | Git secrets scanning | `.github/workflows/git-secrets-scan.yml` |
| `stale-issues.yml` | Stale issue management | `.github/workflows/stale-issues.yml` |

### Calling Reusable Workflows

```yaml
# In language repo: .github/workflows/security.yml
name: Security Scanning

on: [push, pull_request]

jobs:
  semgrep:
    uses: valkey-io/valkey-glide/.github/workflows/semgrep.yml@main
    with:
      config: 'p/csharp'  # Language-specific config

  git-secrets:
    uses: valkey-io/valkey-glide/.github/workflows/git-secrets-scan.yml@main
```

---

## Version Pinning

All external GitHub Actions in shared actions are pinned to commit SHAs (not version tags) for supply chain security:

| Action | SHA | Version |
|--------|-----|---------|
| `actions/checkout` | `11bd71901bbe5b1630ceea73d27597364c9af683` | v4.2.2 |
| `actions/cache` | `0c907a75c2c80ebcb7f088228285e798b750cf8f` | v4.2.1 |
| `actions/setup-python` | `a26af69be951a213d495a4c3e4e4022e16d87065` | v5.6.0 |
| `actions/stale` | `28ca1036281a5e5922ead5184a1bbf96e5fc984e` | v9.0.0 |
| `dtolnay/rust-toolchain` | `d0592fe69e35bc8f12e3dbaf9ad2694d976cb8e3` | 1.80.0 |
| `goto-bus-stop/setup-zig` | `7ab2955eb728f5440978d5824358023be3a2802d` | v2.2.0 |
| `Vampire/setup-wsl` | `887f39deb6c0976365e546926fe66f41b77d65ff` | v6.0.0 |

When updating external actions, always update both the SHA and the version comment.

---

## Complete Workflow Example

Here's a complete example showing how a language repo workflow might use shared actions. Note that `install-shared-dependencies` requires a local wrapper (see [Creating a Local Wrapper](#creating-a-local-wrapper-for-external-repos)), while individual actions can be called directly via submodule.

```yaml
# .github/workflows/ci.yml in valkey-glide-csharp
name: CI

on:
  push:
    branches: [main]
  pull_request:
    branches: [main]

jobs:
  build-and-test:
    strategy:
      matrix:
        os: [ubuntu-latest, macos-latest, windows-latest]
    runs-on: ${{ matrix.os }}

    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      # Option 1: Use local wrapper (requires creating .github/actions/install-shared-dependencies/)
      - name: Install shared dependencies
        uses: ./.github/actions/install-shared-dependencies
        with:
          os: ${{ matrix.os == 'ubuntu-latest' && 'ubuntu' || matrix.os == 'macos-latest' && 'macos' || 'windows' }}
          target: x86_64-unknown-linux-gnu
          server-version: '9.0'

      # Option 2: Call individual actions directly (no local wrapper needed)
      # - name: Install Rust
      #   uses: ./valkey-glide/.github/actions/install-rust
      #   with:
      #     target: x86_64-unknown-linux-gnu
      #
      # - name: Install protoc
      #   uses: ./valkey-glide/.github/actions/install-protoc
      #   with:
      #     github-token: ${{ secrets.GITHUB_TOKEN }}
      #
      # - name: Install Valkey engine
      #   uses: ./valkey-glide/.github/actions/install-engine
      #   with:
      #     engine-version: '9.0'
      #     target: x86_64-unknown-linux-gnu

      - name: Build
        run: dotnet build

      - name: Test
        run: dotnet test

  integration-tests:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
        with:
          submodules: recursive

      - name: Install Rust
        uses: ./valkey-glide/.github/actions/install-rust
        with:
          target: x86_64-unknown-linux-gnu

      - name: Install protoc
        uses: ./valkey-glide/.github/actions/install-protoc
        with:
          github-token: ${{ secrets.GITHUB_TOKEN }}

      - name: Install Valkey engine
        uses: ./valkey-glide/.github/actions/install-engine
        with:
          engine-version: '9.0'
          target: x86_64-unknown-linux-gnu

      - name: Start Valkey servers with modules
        uses: ./valkey-glide/.github/actions/start-valkey-docker
        with:
          engine-version: '9.1'
          cluster-port-start: '8001'

      - name: Run integration tests
        run: dotnet test --filter "Category=Integration"
        env:
          VALKEY_STANDALONE: ${{ env.MODULES_STANDALONE_ENDPOINT }}
          VALKEY_CLUSTER: ${{ env.MODULES_CLUSTER_ENDPOINTS }}
```

---

## Creating a Local Wrapper for External Repos

Since `install-shared-dependencies` cannot be called directly via submodule (due to nested action path resolution), external repos should create their own local wrapper that delegates to the individual shared actions.

### Example: Local install-shared-dependencies Wrapper

Create `.github/actions/install-shared-dependencies/action.yml` in your language repo:

```yaml
name: Install shared software dependencies
description: "Install shared software dependencies using valkey-glide submodule actions."

inputs:
    os:
        description: "The current operating system (see 'os-matrix.json')"
        required: true
    target:
        description: "Specified target for rust toolchain (see 'os-matrix.json')"
        required: true
    server-version:
        description: "Server version to install. Skips server installation if not specified."
        required: false
    github-token:
        description: "GitHub token for protoc installation"
        required: false
        default: ${{ github.token }}

runs:
    using: "composite"
    steps:
        # Platform-specific OS dependencies (inline - these are simple shell commands)
        - name: Install software dependencies for Ubuntu GNU
          shell: bash
          if: "${{ inputs.os == 'ubuntu' }}"
          run: |
              sudo apt update -y
              sudo apt install -y git gcc pkg-config openssl libssl-dev

        - name: Install software dependencies for Amazon-Linux
          shell: bash
          if: "${{ inputs.os == 'amazon-linux' }}"
          run: |
              yum install -y gcc pkgconfig openssl openssl-devel which curl gettext libasan tar --allowerasing

        - name: Install software dependencies for Windows
          if: "${{ runner.os == 'Windows' && runner.arch != 'ARM64' }}"
          uses: Vampire/setup-wsl@887f39deb6c0976365e546926fe66f41b77d65ff # v6.0.0
          with:
              distribution: Ubuntu-22.04
              use-cache: true
              update: true
              additional-packages: python3 python3-pip build-essential git pkg-config libssl-dev

        # Delegate to shared actions from valkey-glide submodule
        - name: Install Rust toolchain
          uses: ./valkey-glide/.github/actions/install-rust
          with:
              target: ${{ inputs.target }}

        - name: Install protoc
          uses: ./valkey-glide/.github/actions/install-protoc
          with:
              github-token: ${{ inputs.github-token }}

        - name: Install server from source
          if: "${{ inputs.server-version && !(runner.os == 'Windows' && runner.arch == 'ARM64') }}"
          uses: ./valkey-glide/.github/actions/install-engine
          with:
              engine-version: ${{ inputs.server-version }}
              target: ${{ inputs.target }}

        - name: Start module servers via Docker (valkey 9.0, ubuntu)
          if: "${{ inputs.server-version == '9.0' && inputs.os == 'ubuntu' }}"
          uses: ./valkey-glide/.github/actions/start-valkey-docker
          with:
              engine-version: ${{ inputs.server-version }}

        - name: Install zig
          if: ${{ contains(inputs.target, 'linux-gnu') }}
          uses: ./valkey-glide/.github/actions/install-zig
          with:
              target: ${{ inputs.target }}
```

### Using the Local Wrapper

Once created, your workflows can call the local wrapper just like main repo does:

```yaml
- name: Install shared software dependencies
  uses: ./.github/actions/install-shared-dependencies
  with:
      os: ${{ matrix.host.os }}
      target: ${{ matrix.host.target }}
      server-version: ${{ matrix.server.version }}
```

This pattern:
- Keeps the workflow interface identical to main repo
- Delegates to shared individual actions from the submodule
- Handles platform-specific dependencies inline (simple shell commands)

---

## Troubleshooting

### Submodule Not Found

If you see errors like "Can't find 'action.yml' file":

1. Ensure submodules are checked out:
   ```yaml
   - uses: actions/checkout@v4
     with:
       submodules: recursive
   ```

2. Verify submodule is initialized locally:
   ```bash
   git submodule update --init --recursive
   ```

### Docker Action Fails on Non-Linux

The `start-valkey-docker` action only works on Linux runners. For other platforms, use a native Valkey installation via `install-engine`.

### Cache Not Working

If Valkey installation always rebuilds:

1. Check cache key format in action output
2. Ensure the version tag exists in the Valkey repository
3. Check GitHub Actions cache limits (10GB per repository)

### Windows ARM64 Issues

Valkey server installation is automatically skipped on Windows ARM64. The `VALKEY_SKIP_INSTALL` environment variable is set to `true` in this case.
