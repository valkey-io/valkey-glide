# ------------------------------------------------------------------------------
# setup.py for valkey-glide-sync
# ------------------------------------------------------------------------------
# This setup script defines the build logic for a Python package that wraps a
# Rust-based FFI layer. It integrates with Cargo to compile the Rust component,
# and vendors required Rust crates (`ffi`, `glide-core`, `glide-logger`,
# `glide-telemetry`, `glide-rdma`) and the
# `glide_shared` Python package when building from source or creating sdists.
#
# It provides:
#
# - A custom `build_ext` command that builds the Rust shared library.
# - A custom `sdist` command that vendors required Rust crates and the
#   `glide_shared` Python package into the source distribution.
# - A custom `build_py` command that ensures vendored dependencies are available
#   for local development and builds.
# - A `clean` command to remove all generated build artifacts.
#
# Environment Variables:
# - `GLIDE_SYNC_RELEASE=1`: enables release mode and triggers vendoring during sdist creation.
# - `RELEASE_MODE=1`: builds the native libraries in release mode; the default when
#   building from the sdist.
# - `GLIDE_SYNC_RDMA=1`: builds the FFI layer with RDMA support; the default when
#   building from the sdist on x86_64 and arm64 Linux and macOS, as in the published wheels.
# - `GLIDE_SYNC_RDMA_TCP=1`: with `GLIDE_SYNC_RDMA=1`, also the `tcp` provider, for
#   development and tests only; `RdmaProvider.Tcp()` is refused by a build without it.
#
# Typical usage:
#   python setup.py build_ext      # Build the Rust shared library
#   python setup.py sdist          # Create a source tarball with vendored dependencies
#   python setup.py bdist_wheel    # Build a wheel
#   python setup.py clean          # Remove all build artifacts
# ------------------------------------------------------------------------------

import os
import platform
import shutil
import subprocess
import sys
import sysconfig
from dataclasses import dataclass
from pathlib import Path

from build_utils import rust_cdylib_filename
from setuptools import Command, setup
from setuptools.command.build_ext import build_ext as build_ext_orig
from setuptools.command.build_py import build_py as build_py_orig
from setuptools.command.sdist import sdist as sdist_orig
from setuptools.dist import Distribution
from wheel.bdist_wheel import bdist_wheel as bdist_wheel_orig  # type: ignore


@dataclass(frozen=True)
class VendorFolder:
    source: Path
    dist: Path


ROOT = Path(__file__).resolve().parent  # glide-sync/
# An sdist carries PKG-INFO; a git checkout does not.
FROM_SDIST = (ROOT / "PKG-INFO").exists()
# The platforms the published wheels build RDMA in: Linux and macOS, x86_64 and arm64.
RDMA_PLATFORM = sys.platform in ("linux", "darwin") and (
    platform.machine().lower() in ("x86_64", "amd64", "aarch64", "arm64")
)

VENDORED_DEPENDENCIES = {
    "glide_shared": VendorFolder(
        source=ROOT.parent / "glide-shared" / "glide_shared",
        dist=ROOT / "glide_shared",
    ),
    "ffi": VendorFolder(
        source=ROOT.parent.parent / "ffi",
        dist=ROOT / "ffi",
    ),
    "glide-core": VendorFolder(
        source=ROOT.parent.parent / "glide-core",
        dist=ROOT / "glide-core",
    ),
    "glide-logger": VendorFolder(
        source=ROOT.parent.parent / "glide-logger",
        dist=ROOT / "glide-logger",
    ),
    "glide-telemetry": VendorFolder(
        source=ROOT.parent.parent / "glide-telemetry",
        dist=ROOT / "glide-telemetry",
    ),
    "glide-rdma": VendorFolder(
        source=ROOT.parent.parent / "glide-rdma",
        dist=ROOT / "glide-rdma",
    ),
}

# Rust source for the _fast_response PyO3 extension (only Cargo.toml + src/)
GLIDE_SHARED_RS_SOURCE = ROOT.parent / "glide-shared"
GLIDE_SHARED_RS_DIST = ROOT / "glide-shared-rs"


def cargo_target_dir(crate_dir: Path) -> Path:
    """Cargo honors CARGO_TARGET_DIR over the per-crate default; so must every
    path that reads cargo's output, or a shared target dir (the CI cache)
    breaks the build. A relative override is resolved against the crate dir,
    which is cargo's cwd at every build site here."""
    override = os.environ.get("CARGO_TARGET_DIR")
    return crate_dir / override if override else crate_dir / "target"


def cargo_output_dir(crate_dir: Path, profile: str) -> Path:
    """Where cargo writes `profile` artifacts. CARGO_BUILD_TARGET (a cross build,
    e.g. x86_64-apple-darwin on an arm64 runner) nests them under the triple."""
    triple = os.environ.get("CARGO_BUILD_TARGET")
    base = cargo_target_dir(crate_dir)
    return base / triple / profile if triple else base / profile


# Helper to safely remove files, directories, or symlinks
def remove_existing(path: Path):
    if path.is_symlink():
        print(f"[INFO] Removing symlink: {path}")
        path.unlink()
    elif path.is_dir():
        print(f"[INFO] Removing directory: {path}")
        shutil.rmtree(path)
    elif path.exists():
        print(f"[INFO] Removing file: {path}")
        path.unlink()


def check_protobuf_modules():
    """The sdist ships the generated protobuf modules; glide_shared imports them."""
    protos = ROOT.parent.parent / "glide-core" / "src" / "protobuf"
    generated = VENDORED_DEPENDENCIES["glide_shared"].source / "protobuf"
    missing = [
        f"{proto.stem}_pb2.py"
        for proto in sorted(protos.glob("*.proto"))
        if not (generated / f"{proto.stem}_pb2.py").exists()
    ]
    if missing:
        raise RuntimeError(
            f"[ERROR] {generated} lacks {', '.join(missing)}; generate them with "
            "`python3 dev.py protobuf` before building the sdist."
        )


def vendor_dependencies():
    """Copy vendored dependencies into local package structure."""
    print("[INFO] Vendoring Rust and Python shared dependencies")

    # Skip local native builds (e.g. the FFI library copied in by dev.py);
    # build_ext builds its own and the client loads glide_shared's copy first.
    ignore = shutil.ignore_patterns(
        "target", "tests", "*.so", "*.dylib", "*.dll", "*.pyd"
    )

    for _name, folder in VENDORED_DEPENDENCIES.items():
        if folder.dist.exists():
            remove_existing(folder.dist)
        print(f"[INFO] Copying {folder.source} -> {folder.dist}")
        shutil.copytree(folder.source, folder.dist, ignore=ignore)

    # Vendor only the Rust build files for glide-shared (Cargo.toml, Cargo.lock
    # + src/); --locked needs the lockfile present in the vendored copy.
    if GLIDE_SHARED_RS_DIST.exists():
        remove_existing(GLIDE_SHARED_RS_DIST)
    GLIDE_SHARED_RS_DIST.mkdir()
    for build_file in ("Cargo.toml", "Cargo.lock"):
        shutil.copy2(
            GLIDE_SHARED_RS_SOURCE / build_file, GLIDE_SHARED_RS_DIST / build_file
        )
    shutil.copytree(GLIDE_SHARED_RS_SOURCE / "src", GLIDE_SHARED_RS_DIST / "src")


def cleanup_vendored():
    """Remove all vendored dependency folders."""
    print("[INFO] Cleaning up vendored dependencies")
    for folder in VENDORED_DEPENDENCIES.values():
        remove_existing(folder.dist)
    remove_existing(GLIDE_SHARED_RS_DIST)


# ------------------------------------------------------------------------------
# Custom setuptools commands
# ------------------------------------------------------------------------------


class CleanCommand(Command):
    """Custom clean command to remove build artifacts."""

    user_options = []  # type: ignore

    def initialize_options(self):
        pass

    def finalize_options(self):
        pass

    def run(self):
        import glob

        paths_to_remove = [
            "build",
            "dist",
            "*.egg-info",
            "glide_shared",
            "glide-shared-rs",
            "ffi",
            "glide-core",
            "glide-logger",
            "glide-telemetry",
            "glide-rdma",
        ]
        for pattern in paths_to_remove:
            # Perform glob under ROOT only
            for match in glob.glob(str(ROOT / pattern)):
                remove_existing(Path(match))


class BinaryDistribution(Distribution):
    """Marks the package as containing binary extensions (e.g., .so)"""

    def has_ext_modules(self):
        return True


class bdist_wheel(bdist_wheel_orig):
    """Customize wheel metadata to mark as non-pure Python"""

    def finalize_options(self):
        super().finalize_options()
        self.root_is_pure = False


class build_ext(build_ext_orig):
    """Builds the Rust FFI library and _fast_response native extension using Cargo"""

    def run(self):
        # pip builds a user's install from the sdist, so by default build what the
        # published wheels hold there: optimized, and with RDMA where they have it.
        release = os.environ.get("RELEASE_MODE", "1" if FROM_SDIST else "0") == "1"
        rdma_default = "1" if FROM_SDIST and RDMA_PLATFORM else "0"

        # Set env for Cargo build
        env = os.environ.copy()
        env.update(
            {
                "GLIDE_NAME": env.get("GLIDE_NAME", "GlidePySync"),
                "GLIDE_VERSION": env.get("GLIDE_VERSION", "0.0.0"),
            }
        )

        # Builds the RDMA support in. libfabric is dynamically loaded only
        # when a client provides an optional RDMA configuration.
        rdma = os.environ.get("GLIDE_SYNC_RDMA", rdma_default) == "1"
        rdma_tcp = os.environ.get("GLIDE_SYNC_RDMA_TCP", "0") == "1"
        cargo_cmd = [
            "cargo",
            "rustc",
            "--lib",
            "--crate-type",
            "cdylib",
            "--locked",
        ] + (["--release"] if release else [])
        if rdma and rdma_tcp:
            cargo_cmd += ["--features", "rdma-tcp-dev"]
        elif rdma:
            cargo_cmd += ["--features", "rdma"]

        ffi_path = VENDORED_DEPENDENCIES["ffi"].dist
        print(
            f"[INFO] Building Rust FFI lib with cargo in {ffi_path}"
            f"{' (RDMA enabled)' if rdma else ''}"
        )
        subprocess.run(
            cargo_cmd,
            cwd=ffi_path,
            env=env,
            check=True,
        )

        # Determine shared library paths based on platform
        target_dir = "release" if release else "debug"
        lib_name = rust_cdylib_filename("glide_ffi", sys.platform)

        built_lib = cargo_output_dir(ffi_path, target_dir) / lib_name
        dest_dir = Path(self.build_lib) / "glide_sync"
        dest_dir.mkdir(parents=True, exist_ok=True)
        print(f"[INFO] Copying {built_lib} -> {dest_dir / lib_name}")
        shutil.copy2(built_lib, dest_dir / lib_name)

        # Build _fast_response native extension from glide-shared Rust crate
        glide_shared_rs = GLIDE_SHARED_RS_DIST
        if not glide_shared_rs.exists():
            glide_shared_rs = GLIDE_SHARED_RS_SOURCE

        print(f"[INFO] Building _fast_response extension in {glide_shared_rs}")
        pyo3_env = env.copy()
        pyo3_env["PYO3_PYTHON"] = sys.executable
        # On macOS, PyO3 extension modules need undefined dynamic_lookup linker flag
        if sys.platform == "darwin":
            pyo3_env["RUSTFLAGS"] = (
                pyo3_env.get("RUSTFLAGS", "")
                + " -C link-arg=-undefined -C link-arg=dynamic_lookup"
            )
        subprocess.run(
            ["cargo", "build", "--locked"] + (["--release"] if release else []),
            cwd=glide_shared_rs,
            env=pyo3_env,
            check=True,
        )

        # Copy the built extension with the correct Python extension suffix
        ext_suffix = sysconfig.get_config_var(
            "EXT_SUFFIX"
        )  # e.g. .cpython-311-darwin.so
        src_lib = cargo_output_dir(glide_shared_rs, target_dir) / rust_cdylib_filename(
            "_fast_response", sys.platform
        )
        dest_shared = Path(self.build_lib) / "glide_shared"
        dest_shared.mkdir(parents=True, exist_ok=True)
        dest_ext = dest_shared / ("_fast_response" + ext_suffix)
        print(f"[INFO] Copying {src_lib} -> {dest_ext}")
        shutil.copy2(src_lib, dest_ext)

        super().run()
        cleanup_vendored()


class sdist(sdist_orig):
    """Vendors Rust sources into the Python package before creating sdist"""

    def run(self):
        print("[INFO] Preparing source distribution (sdist) with vendored Rust sources")
        check_protobuf_modules()
        vendor_dependencies()
        super().run()
        cleanup_vendored()


class build_py(build_py_orig):
    """Ensure required tools are available and vendor glide_shared"""

    def run(self):
        # Check for required tools in PATH and extend PATH if missing
        for tool, hint_path in [("cargo", "~/.cargo/bin"), ("protoc", "~/.local/bin")]:
            if shutil.which(tool) is None:
                os.environ["PATH"] += os.pathsep + os.path.expanduser(hint_path)
                if shutil.which(tool) is None:
                    raise RuntimeError(f"[ERROR] Failed to find {tool} in PATH")

        # Check if we're building from a source distribution (sdist) —
        # the presence of PKG-INFO is a typical indicator.
        if FROM_SDIST:
            # When building from sdist, dependencies were already vendored during sdist creation.
            # Use the vendored folder within the package.
            source = ROOT / "glide_shared"
        else:
            # When building from a local/dev environment, vendor dependencies now.
            vendor_dependencies()
            source = ROOT.parent / "glide-shared" / "glide_shared"
        dest = Path(self.build_lib) / "glide_shared"

        print(f"[INFO] Vendoring glide_shared from {source} -> {dest}")
        shutil.copytree(source, dest, dirs_exist_ok=True)
        super().run()


# ------------------------------------------------------------------------------
# Setup configuration
# ------------------------------------------------------------------------------

setup(
    name="valkey-glide-sync",
    package_data={
        "glide_sync": ["*.so", "*.dll", "*.dylib", "*.pyi", "py.typed"],
        "glide_shared": ["*.so", "*.pyd", "*.dylib"],
    },
    distclass=BinaryDistribution,
    cmdclass={
        "build_py": build_py,
        "build_ext": build_ext,
        "bdist_wheel": bdist_wheel,
        "sdist": sdist,
        "clean": CleanCommand,  # type: ignore
    },
)
