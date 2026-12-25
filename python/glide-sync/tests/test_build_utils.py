# Copyright Valkey GLIDE Project Contributors - SPDX Identifier: Apache-2.0

import sys
from importlib.util import module_from_spec, spec_from_file_location
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import Mock, call

import pytest
import setuptools
from setuptools.command.egg_info import FileList

BUILD_UTILS_PATH = Path(__file__).resolve().parent.parent / "build_utils.py"
BUILD_UTILS_SPEC = spec_from_file_location("glide_sync_build_utils", BUILD_UTILS_PATH)
if BUILD_UTILS_SPEC is None or BUILD_UTILS_SPEC.loader is None:
    raise RuntimeError(f"Unable to load {BUILD_UTILS_PATH}")
BUILD_UTILS = module_from_spec(BUILD_UTILS_SPEC)
BUILD_UTILS_SPEC.loader.exec_module(BUILD_UTILS)
rust_cdylib_filename = BUILD_UTILS.rust_cdylib_filename


@pytest.mark.parametrize(
    ("current_platform", "crate_name", "expected"),
    [
        ("linux", "glide_ffi", "libglide_ffi.so"),
        ("darwin", "glide_ffi", "libglide_ffi.dylib"),
        ("win32", "glide_ffi", "glide_ffi.dll"),
        ("win32", "_fast_response", "_fast_response.dll"),
    ],
)
def test_rust_cdylib_filename(
    current_platform: str, crate_name: str, expected: str
) -> None:
    assert rust_cdylib_filename(crate_name, current_platform) == expected


def test_rust_cdylib_filename_rejects_unknown_platform() -> None:
    with pytest.raises(RuntimeError, match="Unsupported platform: freebsd"):
        rust_cdylib_filename("glide_ffi", "freebsd")


def test_sdist_manifest_includes_build_helper_and_rdma_sources(
    monkeypatch, tmp_path, setup_module
) -> None:
    sources = [
        "build_utils.py",
        str(Path("glide-rdma") / "Cargo.toml"),
        str(Path("glide-rdma") / "src" / "lib.rs"),
        str(Path("glide-rdma") / "glide-libfabric-sys" / "Cargo.toml"),
        str(Path("glide-rdma") / "glide-libfabric-sys" / "build.rs"),
    ]
    for source in sources:
        path = tmp_path / source
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
    monkeypatch.chdir(tmp_path)
    command = setup_module.sdist(setup_module.BinaryDistribution())
    command.template = str(BUILD_UTILS_PATH.with_name("MANIFEST.in"))
    command.filelist = FileList()

    command.read_template()

    assert set(command.filelist.files) == set(sources)


def test_vendor_dependencies_leaves_out_local_native_builds(
    monkeypatch, tmp_path, setup_module
) -> None:
    source = tmp_path / "glide_shared"
    sources = ["__init__.py", str(Path("protobuf") / "command_request_pb2.py")]
    native_builds = [
        "libglide_ffi.so",
        "libglide_ffi.dylib",
        "glide_ffi.dll",
        "_fast_response.cpython-313-x86_64-linux-gnu.so",
        "_fast_response.cp313-win_amd64.pyd",
    ]
    for name in sources + native_builds:
        path = source / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.touch()
    shared_rs = tmp_path / "glide-shared"
    (shared_rs / "src").mkdir(parents=True)
    for build_file in ("Cargo.toml", "Cargo.lock"):
        (shared_rs / build_file).touch()
    dist = tmp_path / "vendored"
    monkeypatch.setattr(
        setup_module,
        "VENDORED_DEPENDENCIES",
        {"glide_shared": setup_module.VendorFolder(source=source, dist=dist)},
    )
    monkeypatch.setattr(setup_module, "GLIDE_SHARED_RS_SOURCE", shared_rs)
    monkeypatch.setattr(setup_module, "GLIDE_SHARED_RS_DIST", tmp_path / "rs-dist")

    setup_module.vendor_dependencies()

    vendored = {str(p.relative_to(dist)) for p in dist.rglob("*") if p.is_file()}
    assert vendored == set(sources)


@pytest.fixture
def setup_module(monkeypatch):
    setup_path = BUILD_UTILS_PATH.with_name("setup.py")
    spec = spec_from_file_location("glide_sync_setup", setup_path)
    assert spec is not None and spec.loader is not None
    module = module_from_spec(spec)
    monkeypatch.setitem(sys.modules, spec.name, module)
    monkeypatch.syspath_prepend(str(setup_path.parent))
    monkeypatch.setattr(setuptools, "setup", Mock())
    spec.loader.exec_module(module)
    return module


def stub_native_builds(monkeypatch, setup_module) -> Mock:
    """Stubs out cargo and the copies of its outputs; returns the copy2 mock."""
    monkeypatch.setattr(setup_module.subprocess, "run", Mock())
    copy = Mock()
    monkeypatch.setattr(setup_module.shutil, "copy2", copy)
    monkeypatch.setattr(
        setup_module.sysconfig, "get_config_var", Mock(return_value=".ext")
    )
    monkeypatch.setattr(setup_module.build_ext_orig, "run", Mock())
    monkeypatch.setattr(setup_module, "cleanup_vendored", Mock())
    return copy


@pytest.mark.parametrize("current_platform", ["linux", "darwin", "win32"])
@pytest.mark.parametrize("target_override", [None, "relative", "absolute"])
@pytest.mark.parametrize("build_target", [None, "x86_64-apple-darwin"])
@pytest.mark.parametrize("release", [False, True])
@pytest.mark.parametrize("rdma", [False, True])
def test_build_ext_uses_cargo_target_and_platform_filenames(
    monkeypatch,
    tmp_path,
    setup_module,
    current_platform,
    target_override,
    build_target,
    release,
    rdma,
):
    if target_override is None:
        monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
        target = Path("target")
    else:
        target = tmp_path / "cache" if target_override == "absolute" else Path("cache")
        monkeypatch.setenv("CARGO_TARGET_DIR", str(target))
    if build_target is None:
        monkeypatch.delenv("CARGO_BUILD_TARGET", raising=False)
    else:
        # A cross build: cargo nests the outputs under the target triple.
        monkeypatch.setenv("CARGO_BUILD_TARGET", build_target)
        target = target / build_target
    monkeypatch.setenv("RELEASE_MODE", "1" if release else "0")
    monkeypatch.setenv("GLIDE_SYNC_RDMA", "1" if rdma else "0")
    ffi_path = tmp_path / "ffi"
    shared_path = tmp_path / "glide-shared"
    shared_path.mkdir()
    monkeypatch.setitem(
        setup_module.VENDORED_DEPENDENCIES,
        "ffi",
        setup_module.VendorFolder(source=ffi_path, dist=ffi_path),
    )
    monkeypatch.setattr(setup_module, "GLIDE_SHARED_RS_DIST", shared_path)
    monkeypatch.setattr(
        setup_module,
        "sys",
        SimpleNamespace(platform=current_platform, executable=sys.executable),
    )
    copy = stub_native_builds(monkeypatch, setup_module)
    command = setup_module.build_ext(setup_module.BinaryDistribution())
    build_lib = tmp_path / "build"
    command.build_lib = str(build_lib)

    command.run()

    ffi_command = [
        "cargo",
        "rustc",
        "--lib",
        "--crate-type",
        "cdylib",
        "--locked",
    ]
    if release:
        ffi_command.append("--release")
    if rdma:
        ffi_command.extend(["--features", "rdma"])
    assert setup_module.subprocess.run.call_args_list[0].args[0] == ffi_command

    profile = "release" if release else "debug"
    ffi_name = rust_cdylib_filename("glide_ffi", current_platform)
    shared_name = rust_cdylib_filename("_fast_response", current_platform)
    assert copy.call_args_list == [
        call(
            ffi_path / target / profile / ffi_name, build_lib / "glide_sync" / ffi_name
        ),
        call(
            shared_path / target / profile / shared_name,
            build_lib / "glide_shared" / "_fast_response.ext",
        ),
    ]


@pytest.mark.parametrize(
    ("from_sdist", "rdma_platform", "build_flags"),
    [
        (False, True, []),
        (True, True, ["--release", "--features", "rdma"]),
        (True, False, ["--release"]),
    ],
)
def test_build_ext_from_sdist_defaults_to_the_wheel_build(
    monkeypatch, tmp_path, setup_module, from_sdist, rdma_platform, build_flags
):
    for name in ("RELEASE_MODE", "GLIDE_SYNC_RDMA", "GLIDE_SYNC_RDMA_TCP"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setattr(setup_module, "FROM_SDIST", from_sdist)
    monkeypatch.setattr(setup_module, "RDMA_PLATFORM", rdma_platform)
    stub_native_builds(monkeypatch, setup_module)
    command = setup_module.build_ext(setup_module.BinaryDistribution())
    command.build_lib = str(tmp_path)

    command.run()

    assert setup_module.subprocess.run.call_args_list[0].args[0] == [
        "cargo",
        "rustc",
        "--lib",
        "--crate-type",
        "cdylib",
        "--locked",
        *build_flags,
    ]


def test_sdist_refuses_without_the_generated_protobuf_modules(
    monkeypatch, tmp_path, setup_module
):
    shared = tmp_path / "glide_shared"
    (shared / "protobuf").mkdir(parents=True)
    (shared / "protobuf" / "response_pb2.py").touch()
    monkeypatch.setitem(
        setup_module.VENDORED_DEPENDENCIES,
        "glide_shared",
        setup_module.VendorFolder(source=shared, dist=tmp_path / "vendored"),
    )
    vendor = Mock()
    monkeypatch.setattr(setup_module, "vendor_dependencies", vendor)

    with pytest.raises(
        RuntimeError,
        match="lacks command_request_pb2.py, connection_request_pb2.py; generate them",
    ):
        setup_module.sdist(setup_module.BinaryDistribution()).run()
    vendor.assert_not_called()
