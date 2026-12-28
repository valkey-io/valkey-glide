# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0
"""PEP 517 build backend for valkey-glide: maturin, plus the glide_ffi library.

maturin builds one extension, glide_shared._fast_response, but the client sends every
request through the glide_ffi library. The release jobs build that library and copy it
into python/glide_shared/ before they run maturin. An sdist carries the library's Rust
sources in ffi-src/ instead, and build_wheel compiles them first, so a wheel built from
the sdist holds what a release wheel holds. The release jobs call maturin directly, so
this backend does not touch the wheels they build.
"""

import os
import platform
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, Mapping, Optional

import maturin
from maturin import (  # noqa: F401 (maturin's own hooks for the rest)
    build_editable,
    get_requires_for_build_editable,
    get_requires_for_build_sdist,
    get_requires_for_build_wheel,
    prepare_metadata_for_build_editable,
    prepare_metadata_for_build_wheel,
)

ROOT = Path(__file__).resolve().parent.parent  # the directory holding pyproject.toml
# An sdist carries PKG-INFO; a git checkout does not.
FROM_SDIST = (ROOT / "PKG-INFO").exists()
SHARED_DIR = ROOT / "python" / "glide_shared"
FFI_SRC = ROOT / "ffi-src"
FFI_SBOM = FFI_SRC / "glide-ffi.cyclonedx.json"

# A git checkout: python/glide-async, two levels below the repository root.
REPO = ROOT.parent.parent
# The crates glide_ffi builds from, the same ones glide-sync's setup.py vendors.
FFI_CRATES = ("ffi", "glide-core", "glide-logger", "glide-telemetry", "glide-rdma")
PROTO_DIR = REPO / "glide-core" / "src" / "protobuf"

# The published wheels build in RDMA, so do the same where they do: Linux and macOS
# on x86_64 and arm64. libfabric loads only when a client asks for RDMA.
RDMA_BY_DEFAULT = sys.platform in ("linux", "darwin") and (
    platform.machine().lower() in ("x86_64", "amd64", "aarch64", "arm64")
)

NATIVE_LIBS = ("*.so", "*.dylib", "*.dll", "*.pyd")

LIB_NAMES = {
    "linux": "libglide_ffi.so",
    "darwin": "libglide_ffi.dylib",
    "win32": "glide_ffi.dll",
}


def build_sdist(
    sdist_directory: str, config_settings: Optional[Mapping[str, Any]] = None
) -> str:
    """Packs glide_shared and the glide_ffi sources next to the client sources.

    GLIDE_FFI_SBOM may name a CycloneDX SBOM of the glide_ffi crates; the sdist
    carries it, and wheels built from the sdist bundle it.
    """
    if FROM_SDIST:  # it already holds everything
        return maturin.build_sdist(sdist_directory, config_settings)
    shared_source = REPO / "python" / "glide-shared" / "glide_shared"
    _check_protobuf_modules(shared_source)
    # A development build leaves its own glide_shared here (dev.py's holds
    # _fast_response, and with --wheel the whole package and the FFI library).
    # Set it aside, so the sdist gets exactly the shared sources and the copy
    # below does not stay behind to shadow glide-shared's.
    dev_build = ROOT / "target" / "glide_shared.dev-build"
    if dev_build.exists():  # an interrupted build left the development build here
        shutil.rmtree(SHARED_DIR, ignore_errors=True)
        dev_build.rename(SHARED_DIR)
    elif SHARED_DIR.exists() and not any(
        lib for pattern in NATIVE_LIBS for lib in SHARED_DIR.glob(pattern)
    ):
        # A killed build's sources copy: every development build holds a native library.
        shutil.rmtree(SHARED_DIR)
    if SHARED_DIR.exists():
        dev_build.parent.mkdir(parents=True, exist_ok=True)
        SHARED_DIR.rename(dev_build)
    try:
        # Sources only: a development build leaves native libraries in glide_shared.
        ignore_built = shutil.ignore_patterns(*NATIVE_LIBS)
        shutil.copytree(shared_source, SHARED_DIR, ignore=ignore_built)
        shutil.rmtree(FFI_SRC, ignore_errors=True)
        # What glide-sync's setup.py and MANIFEST.in leave out of its sdist.
        ignore = shutil.ignore_patterns(
            "target", "tests", "benches", "benchmarks", "docs", "glide-logs"
        )
        for crate in FFI_CRATES:
            shutil.copytree(REPO / crate, FFI_SRC / crate, ignore=ignore)
        sbom = os.environ.get("GLIDE_FFI_SBOM")
        if sbom:
            shutil.copy2(sbom, FFI_SBOM)
        return maturin.build_sdist(sdist_directory, config_settings)
    finally:
        shutil.rmtree(FFI_SRC, ignore_errors=True)
        shutil.rmtree(SHARED_DIR, ignore_errors=True)
        if dev_build.exists():
            dev_build.rename(SHARED_DIR)


def build_wheel(
    wheel_directory: str,
    config_settings: Optional[Mapping[str, Any]] = None,
    metadata_directory: Optional[str] = None,
) -> str:
    args = maturin.get_maturin_pep517_args(config_settings)
    if FROM_SDIST:
        _build_ffi()
        # The release jobs' maturin flags.
        args += [flag for flag in ("--locked", "--strip") if flag not in args]
        if FFI_SBOM.exists():
            args += ["--sbom-include", str(FFI_SBOM.relative_to(ROOT))]
    elif not (SHARED_DIR / _lib_name()).exists():
        raise RuntimeError(
            f"{SHARED_DIR / _lib_name()} is missing. Build the client with "
            "`python3 dev.py build --client async`, or install it from a wheel or the sdist."
        )
    return maturin.build_wheel(
        wheel_directory, {"maturin.build-args": args}, metadata_directory
    )


def _lib_name() -> str:
    try:
        return LIB_NAMES[sys.platform]
    except KeyError:
        raise RuntimeError(
            f"valkey-glide does not support {platform.system()}; it runs on Linux, macOS "
            "and Windows."
        ) from None


def _check_protobuf_modules(shared_dir: Path) -> None:
    missing = [
        f"{proto.stem}_pb2.py"
        for proto in sorted(PROTO_DIR.glob("*.proto"))
        if not (shared_dir / "protobuf" / f"{proto.stem}_pb2.py").exists()
    ]
    if missing:
        raise RuntimeError(
            f"{shared_dir / 'protobuf'} lacks {', '.join(missing)}; generate them with "
            "`python3 dev.py protobuf` before building the sdist."
        )


def _build_ffi() -> None:
    lib_name = _lib_name()
    crate = FFI_SRC / "ffi"
    if not crate.is_dir():
        raise RuntimeError(
            f"This sdist lacks the glide_ffi sources ({crate}); build sdists with "
            "`python3 -m build --sdist`, which runs this backend."
        )
    env = _toolchain_env()
    rdma = os.environ.get("GLIDE_ASYNC_RDMA", "1" if RDMA_BY_DEFAULT else "0")
    # Resolved here: on Windows a child's PATH does not decide which program starts.
    cargo = shutil.which("cargo", path=env.get("PATH")) or "cargo"
    cmd = [cargo, "rustc", "--lib", "--crate-type", "cdylib", "--locked", "--release"]
    if rdma == "1":
        cmd += ["--features", "rdma"]
    print(f"Building the glide_ffi library: {' '.join(cmd)}", flush=True)
    result = subprocess.run(cmd, cwd=crate, env=env)
    if result.returncode != 0:
        hint = (
            " Set GLIDE_ASYNC_RDMA=0 to build it without RDMA." if rdma == "1" else ""
        )
        raise RuntimeError(f"Building the glide_ffi library failed.{hint}")
    # cargo resolves a relative CARGO_TARGET_DIR against its working directory, and
    # nests a cross build's output (CARGO_BUILD_TARGET) under the target triple.
    output_dir = crate / env.get("CARGO_TARGET_DIR", "target")
    if env.get("CARGO_BUILD_TARGET"):
        output_dir /= env["CARGO_BUILD_TARGET"]
    shutil.copy2(output_dir / "release" / lib_name, SHARED_DIR / lib_name)


def _toolchain_env() -> Dict[str, str]:
    env = dict(os.environ)
    if not shutil.which("cargo", path=env.get("PATH")):
        # maturin installs a temporary Rust toolchain this way when cargo is missing
        # (its hooks require puccinialin then); use the same one.
        if env.get("MATURIN_NO_INSTALL_RUST"):
            raise RuntimeError(_missing("Rust (cargo)", "https://rustup.rs"))
        from puccinialin import setup_rust

        env.update(setup_rust())
    if not env.get("PROTOC") and not shutil.which("protoc", path=env.get("PATH")):
        raise RuntimeError(
            _missing(
                "protoc, the Protocol Buffers compiler",
                "https://protobuf.dev/installation/ (or set PROTOC to its path)",
            )
        )
    return env


def _missing(tool: str, where: str) -> str:
    return (
        f"Building valkey-glide from source needs {tool}, which is not on PATH. "
        f"Install it from {where}, or install a prebuilt wheel instead."
    )
