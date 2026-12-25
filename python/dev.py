#!/usr/bin/env python3
# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import argparse
import os
import platform
import subprocess
import sys
import sysconfig
import time
from enum import Enum
from pathlib import Path
from shutil import copy2, copytree, rmtree, which
from typing import Any, Dict, List, Optional


class ClientTarget(str, Enum):
    """Which client(s) to target."""

    ASYNC = "async"
    SYNC = "sync"
    ALL = "all"

    def __str__(self) -> str:
        return self.value


def find_project_root() -> Path:
    root = Path(__file__).resolve().parent.parent
    print(f"[INFO] Project root determined at: {root}")
    return root


venv_ctx: Dict[str, Optional[Path]] = {
    "venv_dir": None,
    "venv_bin_dir": None,
    "python_exe": None,
}

# Constants – Project
PROTO_REL_PATH = "glide-core/src/protobuf"
GLIDE_ROOT = find_project_root()
PYTHON_DIR = GLIDE_ROOT / "python"


def cargo_target_dir(crate_dir: Path) -> Path:
    """Cargo honors CARGO_TARGET_DIR over the per-crate default; so must every
    path that reads cargo's output, or a shared target dir (the CI cache)
    breaks the build. A relative override is resolved against the crate dir,
    which is cargo's cwd at every build site here."""
    override = os.environ.get("CARGO_TARGET_DIR")
    return crate_dir / override if override else crate_dir / "target"


# Constants – FFI
FFI_DIR = GLIDE_ROOT / "ffi"
FFI_OUTPUT_DIR_DEBUG = cargo_target_dir(FFI_DIR) / "debug"
FFI_OUTPUT_DIR_RELEASE = cargo_target_dir(FFI_DIR) / "release"

# Constants – Shared
GLIDE_SHARED_DIR = PYTHON_DIR / "glide-shared"
SHARED_PACKAGE_DIR = GLIDE_SHARED_DIR / "glide_shared"
SHARED_FFI_LIB_NAME_MAP = {
    "Linux": "libglide_ffi.so",
    "Darwin": "libglide_ffi.dylib",
    "Windows": "glide_ffi.dll",
}
SHARED_FFI_LIB = SHARED_PACKAGE_DIR / SHARED_FFI_LIB_NAME_MAP[platform.system()]
SHARED_NATIVE_MODULE = SHARED_PACKAGE_DIR / (
    "_fast_response" + sysconfig.get_config_var("EXT_SUFFIX")
)


# Constants -- Async
GLIDE_ASYNC_DIR = PYTHON_DIR / "glide-async"
ASYNC_VENDORED_SHARED_DIR = GLIDE_ASYNC_DIR / "python" / "glide_shared"

# Constants -- Sync
GLIDE_SYNC_DIR = PYTHON_DIR / "glide-sync"
SYNC_FFI_LIB = GLIDE_SYNC_DIR / "glide_sync" / "libglide_ffi.so"


def find_libglide_ffi(lib_dir: Path) -> Path:
    """
    Searches for the correct shared library file depending on the OS.
    """

    system = platform.system()
    lib_name = SHARED_FFI_LIB_NAME_MAP.get(system)
    if not lib_name:
        raise RuntimeError(f"Unsupported platform: {system}")

    lib_path = lib_dir / lib_name
    if not lib_path.exists():
        raise FileNotFoundError(f"Could not find {lib_name} in {lib_dir}")

    return lib_path


def set_venv_paths(custom_path: Optional[str] = None):
    venv_dir = Path(custom_path).resolve() if custom_path else PYTHON_DIR / ".env"
    venv_bin_dir = venv_dir / "bin"
    python_exe = venv_bin_dir / "python"
    venv_ctx["venv_dir"] = venv_dir
    venv_ctx["venv_bin_dir"] = venv_bin_dir
    venv_ctx["python_exe"] = python_exe


def check_dependencies() -> None:
    print("[INFO] Checking required dependencies...")

    if not which("rustc"):
        print("❌ Error: Rust is not installed.")
        sys.exit(1)
    print(f"[OK] Rust is installed at: {which('rustc')}")

    if not which("protoc"):
        print("❌ Error: protoc is not installed.")
        sys.exit(1)
    print(f"[OK] protoc is installed at: {which('protoc')}")

    version_output: str = subprocess.check_output(["protoc", "--version"], text=True)
    version = version_output.strip().split()[-1]
    major, minor, *_ = map(int, version.split("."))
    print(f"[INFO] Detected protoc version: {version}")
    if major < 3 or (major == 3 and minor < 2):
        print("❌ Error: protoc version must be >= 3.2.0.")
        sys.exit(1)


def prepare_python_env(no_cache: bool = False):
    if venv_ctx["venv_dir"] is None or venv_ctx["venv_bin_dir"] is None:
        print("❌ Error: virtual environment isn't set")
        sys.exit(1)
    if not venv_ctx["venv_dir"].exists():
        print("[INFO] Creating new Python virtual environment...")
        run_command(
            ["python3", "-m", "venv", str(venv_ctx["venv_dir"])], label="venv creation"
        )
    else:
        print("[INFO] Using existing Python virtual environment")

    pip_path = venv_ctx["venv_bin_dir"] / "pip"
    install_cmd = [
        str(pip_path),
        "install",
        "-r",
        str(PYTHON_DIR / "dev_requirements.txt"),
    ]
    if no_cache:
        install_cmd.insert(2, "--no-cache-dir")

    print(f"[INFO] Installing dev requirements using: {' '.join(install_cmd)}")
    run_command(install_cmd, label="pip install requirements", attempts=3)

    install_benchmark_cmd = [
        str(pip_path),
        "install",
        "-r",
        str(GLIDE_ROOT / "benchmarks" / "python" / "requirements.txt"),
    ]
    if no_cache:
        install_benchmark_cmd.insert(2, "--no-cache-dir")

    print(
        f"[INFO] Installing benchmark requirements using: {' '.join(install_benchmark_cmd)}"
    )
    run_command(
        install_benchmark_cmd,
        label="pip install benchmark requirements",
        attempts=3,
    )

    print("[OK] Python environment ready")


def get_venv_env() -> Dict[str, str]:
    env = os.environ.copy()
    env["VIRTUAL_ENV"] = str(venv_ctx["venv_dir"])
    env_path = env.get("PATH", "")
    env["PATH"] = f"{venv_ctx['venv_bin_dir']}{os.pathsep}{env_path}"
    return env


def generate_protobuf_files() -> None:
    proto_src = GLIDE_ROOT / PROTO_REL_PATH
    proto_dst = GLIDE_ROOT / GLIDE_SHARED_DIR / "glide_shared"
    proto_files = list(proto_src.glob("*.proto"))

    if not proto_files:
        print(f"[WARN] No Protobuf files found in {proto_src}")
        return

    print(f"[INFO] Generating Python and .pyi files from Protobuf in: {proto_src}")

    if venv_ctx["venv_bin_dir"] is None:
        print("❌ Error: virtual environment isn't set")
        sys.exit(1)
    mypy_plugin_path = venv_ctx["venv_bin_dir"] / "protoc-gen-mypy"
    if not mypy_plugin_path.exists():
        print("❌ Error: protoc-gen-mypy not found in venv.")
        print(
            f"Hint: Try 'pip install --requirement {PYTHON_DIR}/dev_requirements.txt'"
        )
        sys.exit(1)

    run_command(
        [
            "protoc",
            f"--plugin=protoc-gen-mypy={mypy_plugin_path}",
            f"-Iprotobuf={proto_src}",
            f"--python_out={proto_dst}",
            f"--mypy_out={proto_dst}",
            *map(str, proto_files),
        ],
        label="protoc generation",
        env=get_venv_env(),
    )

    print(f"[OK] Protobuf files (.py + .pyi) generated at: {proto_dst}/protobuf")


def copy_readme_to_package(package_dir: Path) -> None:
    """Copy README.md from python/ to the package directory"""
    source = PYTHON_DIR / "README.md"
    dest = package_dir / "README.md"

    if not source.exists():
        print(f"[WARN] README.md not found at {source}")
        return

    print(f"[INFO] Copying README.md: {source} → {dest}")
    copy2(source, dest)


def join_features(*groups: str) -> str:
    """Joins comma separated Cargo feature lists, dropping empty entries."""
    return ",".join(
        feature.strip()
        for group in groups
        for feature in group.split(",")
        if feature.strip()
    )


def install_glide_shared(
    env: Dict[str, str], release: bool = False, ffi_features: str = ""
) -> Path:
    """
    Installs glide-shared, builds the FFI library, and copies it into glide_shared.
    Returns the path of the built FFI library.
    """
    cmd = [str(venv_ctx["python_exe"]), "-m", "maturin", "develop", "--locked"]
    if release:
        cmd += ["--release"]
    # Don't use zigbuild for glide-shared — it must match the host Python's ABI
    shared_env = {k: v for k, v in env.items() if k != "CARGO_ZIGBUILD_TARGET"}
    run_command(
        cmd,
        cwd=GLIDE_SHARED_DIR,
        env=shared_env,
        label="install glide-shared",
    )

    # Build the FFI library and copy to glide_shared so it can be found
    # without requiring glide-sync to be installed. Always rebuild so
    # the installed library reflects the latest `glide-core` and `ffi`.
    # `cargo` builds incrementally, so this is fast when nothing has changed.
    ffi_build_cmd = [
        "cargo",
        "rustc",
        "--lib",
        "--crate-type",
        "cdylib",
        "--locked",
    ]

    if release:
        ffi_build_cmd += ["--release"]
    if ffi_features:
        ffi_build_cmd += ["--features", ffi_features]

    run_command(
        ffi_build_cmd,
        cwd=FFI_DIR,
        env=shared_env,
        label=f"build FFI library{f' ({ffi_features})' if ffi_features else ''}",
    )

    ffi_output_dir = FFI_OUTPUT_DIR_RELEASE if release else FFI_OUTPUT_DIR_DEBUG
    ffi_lib_path = find_libglide_ffi(ffi_output_dir)
    copy2(ffi_lib_path, SHARED_PACKAGE_DIR / ffi_lib_path.name)

    return ffi_lib_path


def build_async_client_wheel(env: Dict[str, str], release: bool) -> None:
    # 1. Copy shared module
    dest_shared = ASYNC_VENDORED_SHARED_DIR
    if dest_shared.exists():
        rmtree(dest_shared)
    dest_shared.parent.mkdir(parents=True, exist_ok=True)

    print(f"[INFO] Copying glide_shared from: {SHARED_PACKAGE_DIR} to: {dest_shared}")
    copytree(SHARED_PACKAGE_DIR, dest_shared)

    # 2. Build wheel using maturin
    maturin_cmd = ["maturin", "build", "--locked"]
    if release:
        maturin_cmd += ["--release", "--strip"]

    run_command(
        maturin_cmd,
        cwd=GLIDE_ASYNC_DIR,
        env=env,
        label="maturin build async wheel",
    )

    # 3. Find and install wheel. The async wheel builds the glide-shared crate,
    # so maturin writes it to that crate's target directory.
    wheel_dir = cargo_target_dir(GLIDE_SHARED_DIR) / "wheels"
    wheel_files = list(wheel_dir.glob("valkey_glide-*.whl"))
    if not wheel_files:
        raise FileNotFoundError(f"No wheel found in {wheel_dir}")

    # The directory can also hold older wheels (other versions or interpreters, or
    # another checkout's through a shared CARGO_TARGET_DIR); maturin wrote the newest.
    wheel_path = max(wheel_files, key=lambda wheel: wheel.stat().st_mtime)
    print(f"[INFO] Installing async client wheel: {wheel_path}")
    run_command(
        [
            str(venv_ctx["python_exe"]),
            "-m",
            "pip",
            "install",
            "--force-reinstall",
            str(wheel_path),
        ],
        env=env,
        label="install async client wheel",
    )


def build_async_client(
    glide_version: str,
    release: bool,
    no_cache: bool = False,
    wheel: bool = False,
    ffi_features: str = "",
) -> None:
    print(
        f"[INFO] Building async client with version={glide_version} in {'release' if release else 'debug'} mode..."
    )

    # pyproject.toml names README.md as the readme, so maturin needs it for every build
    copy_readme_to_package(GLIDE_ASYNC_DIR)
    env = activate_venv(no_cache)
    env.update(
        {  # Update it with your GLIDE variables
            "GLIDE_VERSION": glide_version,
        }
    )
    install_glide_shared(env, release=release, ffi_features=ffi_features)
    generate_protobuf_files()
    # maturin runs from glide-async but builds the glide-shared crate, so resolve a
    # relative CARGO_TARGET_DIR against that crate, as cargo_target_dir() does.
    env["CARGO_TARGET_DIR"] = str(cargo_target_dir(GLIDE_SHARED_DIR))

    if wheel:
        return build_async_client_wheel(env, release)

    # maturin needs the glide_shared folder that holds the native module it
    # builds; the glide-shared install above provides the package itself.
    ASYNC_VENDORED_SHARED_DIR.mkdir(parents=True, exist_ok=True)
    cmd = [str(venv_ctx["python_exe"]), "-m", "maturin", "develop", "--locked"]
    if release:
        cmd += ["--release", "--strip"]

    run_command(
        cmd,
        cwd=GLIDE_ASYNC_DIR,
        env=env,
        label="maturin develop",
        attempts=3,
    )
    print("[OK] Async client build completed")


def build_sync_client_wheel(env: Dict[str, str]) -> None:
    print("[INFO] Building sync client wheel with `python -m build`")

    # copying README.md is needed for it to be included in the sdist
    copy_readme_to_package(GLIDE_SYNC_DIR)
    run_command(
        [str(venv_ctx["python_exe"]), "-m", "build"],
        cwd=GLIDE_SYNC_DIR,
        env=env,
        label="build sync wheel",
    )

    wheel_files = list((GLIDE_SYNC_DIR / "dist").glob("*.whl"))
    if not wheel_files:
        raise FileNotFoundError("No wheel found in 'dist/' after building sync client.")

    wheel_path = wheel_files[0]
    print(f"[INFO] Installing sync client wheel: {wheel_path}")
    run_command(
        [
            str(venv_ctx["python_exe"]),
            "-m",
            "pip",
            "install",
            "--force-reinstall",
            str(wheel_path),
        ],
        env=env,
        label="install sync wheel",
    )


def build_sync_client(
    glide_version: str,
    release: bool,
    no_cache: bool,
    wheel: bool = False,
    ffi_features: str = "",
    features: str = "",
) -> None:
    print(
        f"[INFO] Building sync client with version={glide_version} in {'release' if release else 'debug'} mode..."
    )
    # The venv comes first: protobuf generation runs protoc-gen-mypy out of it,
    # so generating beforehand fails on a host that has no venv yet. Building
    # every client hides this, because the async build creates the venv before
    # this one runs.
    env = activate_venv(no_cache)
    generate_protobuf_files()
    env["GLIDE_VERSION"] = glide_version
    if release:
        env["RELEASE_MODE"] = "1"

    # Optionally clean build artifacts
    if no_cache:
        run_command(
            [str(venv_ctx["python_exe"]), "setup.py", "clean"],
            cwd=GLIDE_SYNC_DIR,
            label="Clean all build artifacts",
            env=env,
        )

    if ffi_features:
        # setup.py reads these for the sdist/wheel path.
        env["GLIDE_SYNC_RDMA"] = "1"
        if ffi_features == "rdma-tcp-dev":
            env["GLIDE_SYNC_RDMA_TCP"] = "1"

    if wheel:
        return build_sync_client_wheel(env)

    libglide_ffi_path = install_glide_shared(
        env, release=release, ffi_features=join_features(ffi_features, features)
    )
    env.update(
        {  # Update it with your GLIDE variables
            "GLIDE_VERSION": glide_version,
        }
    )

    # Copy to glide_sync package dir
    dest_path = SYNC_FFI_LIB
    print(f"[INFO] Copying: {libglide_ffi_path} to: {dest_path}")
    copy2(libglide_ffi_path, dest_path)

    print(f"[INFO] Installing glide-sync: {GLIDE_SYNC_DIR}")
    run_command(
        [str(venv_ctx["python_exe"]), "-m", "pip", "install", "."],
        cwd=GLIDE_SYNC_DIR,
        env=env,
        label="install glide-sync",
        attempts=3,
    )
    print("[OK] Sync client build completed")


def _cargo_clean(crate_dir: Path) -> None:
    """Run `cargo clean` for a crate if it has a Cargo.toml."""
    if not (crate_dir / "Cargo.toml").exists():
        return
    run_command(
        ["cargo", "clean"],
        cwd=crate_dir,
        label=f"cargo clean ({crate_dir.name})",
    )


def clean_clients(client: ClientTarget) -> None:
    """Clean build artifacts for the selected client(s)."""

    # Clean shared artifacts.
    _cargo_clean(GLIDE_SHARED_DIR)
    _cargo_clean(FFI_DIR)
    SHARED_FFI_LIB.unlink(missing_ok=True)
    SHARED_NATIVE_MODULE.unlink(missing_ok=True)

    # Clean async-only artifacts.
    if client in (ClientTarget.ASYNC, ClientTarget.ALL):
        rmtree(ASYNC_VENDORED_SHARED_DIR, ignore_errors=True)

    # Clean sync-only artifacts.
    if client in (ClientTarget.SYNC, ClientTarget.ALL):
        # Prefer the venv interpreter (it has setuptools; a system/Homebrew
        # python3 that launched dev.py may not), but fall back to the current
        # interpreter when no venv exists yet so `clean` never dies before
        # removing SYNC_FFI_LIB.
        venv_python = venv_ctx["python_exe"]
        clean_python = (
            str(venv_python)
            if venv_python is not None and venv_python.exists()
            else sys.executable
        )
        run_command(
            [clean_python, "setup.py", "clean"],
            cwd=GLIDE_SYNC_DIR,
            label="setup.py clean",
        )
        SYNC_FFI_LIB.unlink(missing_ok=True)

    print("[OK] Clean completed")


def run_command(
    cmd: List[str],
    cwd: Optional[Path] = None,
    env: Optional[dict] = None,
    label: Optional[str] = None,
    attempts: int = 1,
) -> None:
    label = label or cmd[0]
    print(f"[INFO] Running {label}...")

    for attempt in range(1, attempts + 1):
        try:
            subprocess.run(
                cmd,
                cwd=cwd,
                check=True,
                env=env,
                stderr=subprocess.PIPE,  # Only capture stderr
                text=True,
            )
            print(f"[OK] {label} completed successfully.")
            return
        except subprocess.CalledProcessError as e:
            if attempt < attempts:
                print(
                    f"[WARN] {label} failed (attempt {attempt}/{attempts}), retrying..."
                )
                if e.stderr:
                    print(e.stderr.strip())
                time.sleep(attempt * 5)
                continue
            _report_command_failure(label, e)


def _report_command_failure(label: str, e: subprocess.CalledProcessError) -> None:
    print(f"❌ Error while running {label}: ")
    print(f"Command: {' '.join(e.cmd)}")
    print(f"Exit code: {e.returncode}")
    if e.stderr:
        print("--- STDERR ---")
        print(e.stderr.strip())
    sys.exit(e.returncode)


def activate_venv(no_cache: bool = False) -> Dict[Any, Any]:
    prepare_python_env(no_cache)
    env = os.environ.copy()
    env["VIRTUAL_ENV"] = str(venv_ctx["venv_dir"])
    env_path = env["PATH"]
    env["PATH"] = f"{venv_ctx['venv_bin_dir']}:{env_path}"  # noqa: E231
    return env


def run_linters(check_only: bool = False) -> None:
    print("[INFO] Running Python linters...")
    env = activate_venv()
    generate_protobuf_files()

    isort_args = ["isort", ".", "--profile black"]
    black_args = ["black", "."]

    if check_only:
        isort_args.extend(["--check", "--diff"])
        black_args.extend(["--check", "--diff"])

    run_command(isort_args, cwd=PYTHON_DIR, label="isort", env=env)
    run_command(black_args, cwd=PYTHON_DIR, label="black", env=env)
    run_command(["flake8", "."], cwd=PYTHON_DIR, label="flake8", env=env)
    run_command(["mypy", ".."], cwd=PYTHON_DIR, label="mypy", env=env)

    print("[OK] All linters completed successfully.")


def run_tests(
    extra_args: Optional[List[str]] = None, mock_pubsub: bool = False
) -> None:
    print("[INFO] Running test suite...")
    env = get_venv_env()

    cmd = ["pytest", "-v"]
    if mock_pubsub:
        cmd.append("--mock-pubsub")
    if extra_args:
        cmd += extra_args

    run_command(cmd, cwd=PYTHON_DIR, label="pytest", env=env)
    print("[OK] Tests completed successfully")


def main() -> None:
    parser = argparse.ArgumentParser(
        description="Dev utility for building, testing, and linting Glide components.",
        epilog="""
Examples:
    python dev.py build                                   # Build the async client in debug mode
    python dev.py build --client async --mode release     # Build the async client in release mode
    python dev.py build --client sync                     # Build the sync client
    python dev.py build --client sync --rdma              # Build the sync client with RDMA and the tcp provider
    python dev.py build --client sync --mode release --rdma  # Build the sync client with RDMA as released
    python dev.py protobuf                                # Generate Python protobuf files (.py and .pyi)
    python dev.py lint                                    # Run Python linters
    python dev.py test                                    # Run all tests
    python dev.py clean                                   # Remove all client build artifacts
    python dev.py clean --client async                    # Remove async client build artifacts
        """,
        formatter_class=argparse.RawTextHelpFormatter,
    )

    # Parse venv path globally before subparsers
    parser.add_argument(
        "--venv",
        type=str,
        default=None,
        help="Optional path to the virtual environment to use (default: python/.env)",
    )

    # Build subparsers for each command.
    subparsers = parser.add_subparsers(dest="command", required=True)

    build_parser = subparsers.add_parser("build", help="Build the Python clients")
    build_parser.add_argument(
        "--client",
        default=ClientTarget.ALL,
        type=ClientTarget,
        choices=list(ClientTarget),
        help="Which client to build: 'async', 'sync', or 'all' to build both.",
    )
    build_parser.add_argument(
        "--mode", choices=["debug", "release"], default="debug", help="Build mode"
    )
    build_parser.add_argument(
        "--no-cache",
        action="store_true",
        help="Install Python dependencies without cache",
    )
    build_parser.add_argument(
        "--glide-version",
        type=str,
        default="unknown",
        help="Specify the client version that will be used for server identification and displayed in CLIENT INFO output",
    )
    build_parser.add_argument(
        "--wheel",
        action="store_true",
        help="Build the client to wheel and install it from the built wheel.",
    )
    build_parser.add_argument(
        "--features",
        help="Comma separated list of Rust features for the FFI library",
        default="",
    )
    build_parser.add_argument(
        "--rdma",
        action="store_true",
        help="Build the FFI library with RDMA support (sync client only). In debug "
        "mode this includes the tcp provider the RDMA tests use; in release mode "
        "it does not, as in the published wheels.",
    )

    subparsers.add_parser(
        "protobuf", help="Generate Python protobuf files including .pyi stubs"
    )

    lint_parser = subparsers.add_parser("lint", help="Run all Python linters")
    lint_parser.add_argument(
        "--check",
        action="store_true",
        help="Only check code formatting without modifying files",
    )

    test_parser = subparsers.add_parser("test", help="Run all Python tests")
    test_parser.add_argument(
        "--args",
        nargs=argparse.REMAINDER,
        help="Additional arguments to pass to pytest",
    )
    test_parser.add_argument(
        "--mock-pubsub",
        action="store_true",
        help="Indicate running with mock pubsub (skips connection kill tests)",
    )

    clean_parser = subparsers.add_parser("clean", help="Remove client build artifacts")
    clean_parser.add_argument(
        "--client",
        default=ClientTarget.ALL,
        type=ClientTarget,
        choices=list(ClientTarget),
        help="Which client's artifacts to clean: 'async', 'sync', or 'all'.",
    )

    # Run command
    args = parser.parse_args()
    check_dependencies()
    set_venv_paths(args.venv)

    if args.command == "build":
        version = args.glide_version
        release = args.mode == "release"
        no_cache = args.no_cache
        wheel = args.wheel
        features = args.features
        if features and wheel and args.client == ClientTarget.SYNC:
            # setup.py builds the sync wheel's FFI library and only reads --rdma.
            build_parser.error("--features does not apply to a sync-only --wheel build")
        if not args.rdma:
            ffi_features = ""
        elif release:
            ffi_features = "rdma"
        else:
            ffi_features = "rdma-tcp-dev"
        if args.client in (ClientTarget.ASYNC, ClientTarget.ALL):
            print(f"🛠 Building async client ({args.mode} mode)...")
            build_async_client(
                version, release, no_cache, wheel, join_features(ffi_features, features)
            )
        if args.client in (ClientTarget.SYNC, ClientTarget.ALL):
            print(f"🛠 Building sync client ({args.mode} mode)...")
            build_sync_client(version, release, no_cache, wheel, ffi_features, features)

    elif args.command == "protobuf":
        print("📦 Generating protobuf Python files...")
        activate_venv()
        generate_protobuf_files()

    elif args.command == "lint":
        print("🔍 Running linters...")
        run_linters(check_only=args.check)

    elif args.command == "test":
        print("🧪 Running tests...")
        run_tests(args.args, mock_pubsub=args.mock_pubsub)

    elif args.command == "clean":
        print(f"🧹 Cleaning {args.client} client build artifacts...")
        clean_clients(args.client)

    print("[✅ DONE] Task completed successfully.")


if __name__ == "__main__":
    main()
